use std::cell::OnceCell;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Condvar, Mutex, MutexGuard, Weak,
};
use std::time::{Duration, Instant};

use super::detection_schedule::DetectionActivity;
use super::{
    mark_detection_content_changed, OutputWatch, PaneRuntime, PaneRuntimeIo, PaneTerminal,
    TerminalCompressionWake, MIN_PANE_COLS, MIN_PANE_ROWS,
};

const QUIET_PERIOD: Duration = Duration::from_millis(150);
pub(super) type PaneSize = (u16, u16, u32, u32);

pub(super) fn pane_size(rows: u16, cols: u16, cell_width_px: u32, cell_height_px: u32) -> PaneSize {
    (
        rows.max(MIN_PANE_ROWS),
        cols.max(MIN_PANE_COLS),
        cell_width_px,
        cell_height_px,
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) struct ResizeEffects<'a> {
    terminal: &'a PaneTerminal,
    io: &'a PaneRuntimeIo,
    compression: &'a TerminalCompressionWake,
    output_watch: &'a OutputWatch,
    content_seq: &'a AtomicU64,
    detection_content_seq: &'a DetectionActivity,
}

impl<'a> ResizeEffects<'a> {
    pub(super) fn for_runtime(runtime: &'a PaneRuntime) -> Self {
        Self {
            terminal: &runtime.terminal,
            io: &runtime.io,
            compression: &runtime.compression.wake,
            output_watch: &runtime.output_watch,
            content_seq: &runtime.content_seq,
            detection_content_seq: &runtime.detection_content_seq,
        }
    }

    pub(super) fn apply(&self, size: PaneSize, content_guard: MutexGuard<'_, ()>) {
        let (rows, cols, cell_width_px, cell_height_px) = size;
        self.content_seq.fetch_add(1, Ordering::AcqRel);
        let responses = self
            .terminal
            .resize(rows, cols, cell_width_px, cell_height_px);
        self.content_seq.fetch_add(1, Ordering::Release);
        drop(content_guard);
        self.output_watch.notify();
        self.compression.wake();
        mark_detection_content_changed(self.detection_content_seq);
        self.io
            .resize(rows, cols, cell_width_px, cell_height_px, responses);
    }
}

pub(super) struct ResizeTarget {
    queue: Weak<ResizeQueue>,
    // Requests can be published without waiting for any terminal work.
    request: Mutex<Option<(u64, PaneSize)>>,
    // Held through the PTY enqueue, so it observes the same ordering as the terminal.
    applied: Mutex<PaneSize>,
    terminal: Arc<PaneTerminal>,
    io: PaneRuntimeIo,
    compression: TerminalCompressionWake,
    output_watch: Arc<OutputWatch>,
    content_write_lock: Arc<Mutex<()>>,
    content_seq: Arc<AtomicU64>,
    detection_content_seq: Arc<DetectionActivity>,
}

impl ResizeTarget {
    pub(super) fn new(runtime: &PaneRuntime, queue: &Arc<ResizeQueue>, applied: PaneSize) -> Self {
        Self {
            queue: Arc::downgrade(queue),
            request: Mutex::new(Some((0, applied))),
            applied: Mutex::new(applied),
            terminal: runtime.terminal.clone(),
            io: runtime.io.clone(),
            compression: runtime.compression.notifier(),
            output_watch: runtime.output_watch.clone(),
            content_write_lock: runtime.content_write_lock.clone(),
            content_seq: runtime.content_seq.clone(),
            detection_content_seq: runtime.detection_content_seq.clone(),
        }
    }

    fn key(&self) -> usize {
        std::ptr::from_ref(self) as usize
    }

    pub(super) fn schedule(self: &Arc<Self>, queue: &ResizeQueue, size: PaneSize) {
        let generation = {
            let mut request = lock(&self.request);
            let generation = request.map_or(0, |(generation, _)| generation.wrapping_add(1));
            *request = Some((generation, size));
            generation
        };
        let mut state = lock(&queue.state);
        let was_empty = state.pending.is_empty();
        state.quiet_until = Some(Instant::now() + QUIET_PERIOD);
        state
            .pending
            .entry(self.key())
            .and_modify(|job| job.generation = generation)
            .or_insert_with(|| ResizeJob {
                target: Arc::downgrade(self),
                generation,
            });
        if was_empty {
            queue.wake.notify_one();
        }
    }

    fn apply_queued(&self, generation: u64) {
        let mut applied = lock(&self.applied);
        let content_guard = lock(&self.content_write_lock);
        let request = *lock(&self.request);
        let Some((current_generation, wanted)) = request else {
            return;
        };
        if current_generation == generation && wanted != *applied {
            self.effects().apply(wanted, content_guard);
            *applied = wanted;
        }
    }

    pub(super) fn finish(&self, size: Option<PaneSize>) {
        *lock(&self.request) = None;
        if let Some(queue) = self.queue.upgrade() {
            let mut state = lock(&queue.state);
            if state.pending.remove(&self.key()).is_some() && state.pending.is_empty() {
                queue.wake.notify_one();
            }
        }
        let applied = lock(&self.applied);
        if let Some(size) = size.filter(|size| *size != *applied) {
            self.effects().apply(size, lock(&self.content_write_lock));
        }
    }

    fn effects(&self) -> ResizeEffects<'_> {
        ResizeEffects {
            terminal: &self.terminal,
            io: &self.io,
            compression: &self.compression,
            output_watch: &self.output_watch,
            content_seq: &self.content_seq,
            detection_content_seq: &self.detection_content_seq,
        }
    }
}

struct ResizeJob {
    target: Weak<ResizeTarget>,
    generation: u64,
}

impl ResizeJob {
    fn apply(self) {
        if let Some(target) = self.target.upgrade() {
            target.apply_queued(self.generation);
        }
    }
}

#[derive(Default)]
struct ResizeQueueState {
    pending: HashMap<usize, ResizeJob>,
    quiet_until: Option<Instant>,
    in_flight: bool,
    stopped: bool,
}

#[derive(Default)]
pub(super) struct ResizeQueue {
    state: Mutex<ResizeQueueState>,
    wake: Condvar,
}

impl ResizeQueue {
    fn wait<'a>(
        &self,
        state: MutexGuard<'a, ResizeQueueState>,
    ) -> MutexGuard<'a, ResizeQueueState> {
        self.wake
            .wait(state)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn run(&self) {
        let mut state = lock(&self.state);
        let mut batch = HashMap::new();
        while !state.stopped {
            if state.pending.is_empty() {
                state = self.wait(state);
                continue;
            }
            if let Some(quiet_until) = state.quiet_until {
                let remaining = quiet_until.saturating_duration_since(Instant::now());
                if !remaining.is_zero() {
                    (state, _) = self
                        .wake
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                }
            }
            std::mem::swap(&mut state.pending, &mut batch);
            state.in_flight = true;
            drop(state);
            for (_, job) in batch.drain() {
                job.apply();
            }
            state = lock(&self.state);
            state.in_flight = false;
            self.wake.notify_all();
        }
    }
}

/// One debounced resize queue per server. Only the server thread can schedule or flush it.
#[derive(Default)]
pub(crate) struct BackgroundPaneResizer {
    queue: OnceCell<Option<Arc<ResizeQueue>>>,
}

impl BackgroundPaneResizer {
    pub(super) fn queue(&self) -> Option<&Arc<ResizeQueue>> {
        self.queue
            .get_or_init(|| {
                let queue = Arc::new(ResizeQueue::default());
                let worker = queue.clone();
                match crate::thread_spawn::spawn_named("herdr-pane-resize", move || worker.run()) {
                    Ok(_) => Some(queue),
                    Err(err) => {
                        tracing::warn!(%err, "could not start background pane resizer");
                        None
                    }
                }
            })
            .as_ref()
    }

    #[cfg(any(unix, test))]
    pub(crate) fn flush(&self) {
        let Some(Some(queue)) = self.queue.get() else {
            return;
        };
        let mut state = lock(&queue.state);
        while state.in_flight {
            state = queue.wait(state);
        }
        let pending = std::mem::take(&mut state.pending);
        drop(state);
        for (_, job) in pending {
            job.apply();
        }
    }

    #[cfg(test)]
    pub(crate) fn manual_for_test() -> Self {
        Self {
            queue: OnceCell::from(Some(Arc::default())),
        }
    }
}

impl Drop for BackgroundPaneResizer {
    fn drop(&mut self) {
        if let Some(Some(queue)) = self.queue.get() {
            let mut state = lock(&queue.state);
            state.stopped = true;
            queue.wake.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::watch;

    fn runtime_with_resize_receiver() -> (PaneRuntime, watch::Receiver<PaneSize>) {
        let runtime = PaneRuntime::test_with_scrollback_bytes(80, 24, 4096, b"history");
        let PaneRuntimeIo::TestChannel { resize_tx, .. } = &runtime.io else {
            unreachable!("test runtime uses a resize channel");
        };
        let resize_rx = resize_tx.subscribe();
        (runtime, resize_rx)
    }

    #[tokio::test]
    async fn latest_hidden_size_wins_without_losing_intervening_output() {
        let worker = BackgroundPaneResizer::manual_for_test();
        let (runtime, resize_rx) = runtime_with_resize_receiver();
        runtime.schedule_background_resize(&worker, 30, 100, 8, 16);
        let _ = runtime.test_process_pty_bytes(b"\r\nbetween");
        let before_resize = runtime.content_seq();
        runtime.schedule_background_resize(&worker, 32, 110, 9, 18);
        assert_eq!(runtime.current_size(), (32, 110));
        assert_eq!(runtime.terminal_dimensions(), Some((80, 24)));
        assert!(!resize_rx.has_changed().unwrap());

        worker.flush();

        assert_eq!(runtime.content_seq(), before_resize + 2);
        assert_eq!(runtime.terminal_dimensions(), Some((110, 32)));
        assert_eq!(*resize_rx.borrow(), (32, 110, 9, 18));
        assert!(runtime
            .recent_unwrapped_text_snapshot(usize::MAX)
            .text
            .contains("between"));
    }

    #[tokio::test]
    async fn background_worker_delivers_resize_without_a_flush() {
        let worker = BackgroundPaneResizer::default();
        let (runtime, mut resize_rx) = runtime_with_resize_receiver();

        runtime.schedule_background_resize(&worker, 29, 103, 8, 16);
        tokio::time::timeout(Duration::from_secs(2), resize_rx.changed())
            .await
            .expect("resize worker did not wake")
            .expect("resize channel closed");

        assert_eq!(*resize_rx.borrow(), (29, 103, 8, 16));
        assert_eq!(runtime.terminal_dimensions(), Some((103, 29)));
    }

    #[tokio::test]
    async fn dropping_a_pane_releases_its_pending_resize() {
        let worker = BackgroundPaneResizer::manual_for_test();
        let (runtime, resize_rx) = runtime_with_resize_receiver();
        runtime.schedule_background_resize(&worker, 30, 100, 8, 16);

        drop(runtime);

        assert!(resize_rx.has_changed().is_err());
        assert!(lock(&worker.queue().unwrap().state).pending.is_empty());
    }

    #[tokio::test]
    async fn synchronous_resize_beats_a_job_already_removed_from_the_queue() {
        let worker = BackgroundPaneResizer::manual_for_test();
        let (runtime, resize_rx) = runtime_with_resize_receiver();
        runtime.schedule_background_resize(&worker, 30, 100, 8, 16);
        let queue = worker.queue().unwrap();
        let queued_job = std::mem::take(&mut lock(&queue.state).pending)
            .into_values()
            .next()
            .unwrap();
        // The worker may already have upgraded its weak reference before the tab is shown.
        let _worker_target = queued_job.target.upgrade().unwrap();

        runtime.resize(31, 101, 9, 18);
        queued_job.apply();

        assert_eq!(runtime.terminal_dimensions(), Some((101, 31)));
        assert_eq!(*resize_rx.borrow(), (31, 101, 9, 18));
        assert_eq!(runtime.content_seq(), 2);
    }

    #[tokio::test]
    async fn returning_to_the_original_size_does_not_reflow_or_resize_the_pty() {
        let worker = BackgroundPaneResizer::manual_for_test();
        let (runtime, mut resize_rx) = runtime_with_resize_receiver();
        runtime.schedule_background_resize(&worker, 30, 100, 8, 16);
        runtime.schedule_background_resize(&worker, 24, 80, 0, 0);
        let before = runtime.content_seq();

        worker.flush();

        assert_eq!(runtime.content_seq(), before);
        assert_eq!(runtime.terminal_dimensions(), Some((80, 24)));
        assert!(!resize_rx.has_changed().unwrap());

        runtime.schedule_background_resize(&worker, 24, 80, 9, 18);
        runtime.resize(24, 80, 9, 18);
        assert_eq!(*resize_rx.borrow_and_update(), (24, 80, 9, 18));
        assert_eq!(runtime.content_seq(), before + 2);
        worker.flush();
        assert!(!resize_rx.has_changed().unwrap());
    }
}
