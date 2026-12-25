//! Signals API readers when a pane's output or viewport changes.

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex, MutexGuard,
};

use super::TerminalReadSnapshot;
use crate::api::schema::{ReadFormat, ReadSource};
use crate::ipc::WaitSignal;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct OutputReadOptions {
    pub(crate) source: ReadSource,
    pub(crate) format: ReadFormat,
    pub(crate) lines: Option<u32>,
}

#[derive(Debug, Default)]
struct OutputReadCache {
    revision: (u64, bool),
    snapshots: HashMap<OutputReadOptions, Arc<TerminalReadSnapshot>>,
}

/// Per-pane output notification. With no waiter, a notification is one atomic load.
#[derive(Debug, Default)]
pub(crate) struct OutputWatch {
    waiters: AtomicUsize,
    listeners: Mutex<Vec<Arc<OutputChange>>>,
    reads: Mutex<OutputReadCache>,
}

impl OutputWatch {
    /// Call after the output is readable.
    pub(super) fn notify(&self) {
        // A snapshot takes the same terminal lock as a concurrent PTY write. If
        // the snapshot goes first, registration precedes this load through that
        // lock; if the write goes first, the snapshot already sees the change.
        if self.waiters.load(Ordering::Relaxed) == 0 {
            return;
        }
        for change in self.listeners().iter() {
            // Further output is covered by the same notification until rearmed.
            if !change.pending.load(Ordering::Relaxed) {
                change.pending.store(true, Ordering::Release);
                change.signal.notify();
            }
        }
    }

    pub(super) fn viewport_changed(&self) {
        self.reads().snapshots.clear();
        self.notify();
    }

    pub(super) fn read(
        &self,
        content_revision: u64,
        options: OutputReadOptions,
        fallback_pending: impl Fn() -> bool,
        extract: impl FnOnce() -> TerminalReadSnapshot,
    ) -> Arc<TerminalReadSnapshot> {
        let mut cache = self.reads();
        // PTY writes (including screen switches), clears and resizes advance
        // content_revision; viewport changes and the last disarm clear the cache.
        // ConPTY can also refresh fallback history during a read.
        let before = (content_revision, fallback_pending());
        if cache.revision != before {
            cache.snapshots.clear();
        } else if let Some(snapshot) = cache.snapshots.get(&options) {
            return Arc::clone(snapshot);
        }
        let snapshot = Arc::new(extract());
        let after = (content_revision, fallback_pending());
        if before != after {
            cache.snapshots.clear();
        }
        cache.revision = after;
        cache.snapshots.insert(options, Arc::clone(&snapshot));
        snapshot
    }

    fn reads(&self) -> MutexGuard<'_, OutputReadCache> {
        self.reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn listeners(&self) -> MutexGuard<'_, Vec<Arc<OutputChange>>> {
        self.listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Debug)]
struct OutputChange {
    pending: AtomicBool,
    signal: Arc<WaitSignal>,
}

#[derive(Debug)]
struct OutputWaiter {
    watch: Arc<OutputWatch>,
    change: Arc<OutputChange>,
}

impl OutputWaiter {
    fn new(watch: Arc<OutputWatch>, signal: &Arc<WaitSignal>) -> Self {
        let change = Arc::new(OutputChange {
            pending: AtomicBool::new(false),
            signal: Arc::clone(signal),
        });
        watch.waiters.fetch_add(1, Ordering::Relaxed);
        watch.listeners().push(Arc::clone(&change));
        Self { watch, change }
    }
}

impl Drop for OutputWaiter {
    fn drop(&mut self) {
        let mut cache = self.watch.reads();
        let mut listeners = self.watch.listeners();
        if let Some(index) = listeners
            .iter()
            .position(|change| Arc::ptr_eq(change, &self.change))
        {
            listeners.swap_remove(index);
        }
        if self.watch.waiters.fetch_sub(1, Ordering::Relaxed) == 1 {
            cache.snapshots.clear();
        }
    }
}

/// The app arms this before taking a snapshot, so one reader cannot consume
/// another reader's notifications.
#[derive(Debug, Clone, Default)]
pub(crate) struct OutputWaitSlot(Arc<OutputWaitSlotInner>);

#[derive(Debug, Default)]
struct OutputWaitSlotInner {
    waiter: Mutex<Option<OutputWaiter>>,
    signal: Arc<WaitSignal>,
}

impl PartialEq for OutputWaitSlot {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for OutputWaitSlot {}

impl OutputWaitSlot {
    pub(crate) fn new(signal: &Arc<WaitSignal>) -> Self {
        Self(Arc::new(OutputWaitSlotInner {
            waiter: Mutex::default(),
            signal: Arc::clone(signal),
        }))
    }

    pub(super) fn arm(&self, watch: &Arc<OutputWatch>) {
        let mut slot = self.waiter();
        match slot.as_ref() {
            Some(waiter) if Arc::ptr_eq(&waiter.watch, watch) => {
                let _listeners = watch.listeners();
                waiter.change.pending.store(false, Ordering::Relaxed);
            }
            _ => *slot = Some(OutputWaiter::new(Arc::clone(watch), &self.0.signal)),
        }
    }

    pub(crate) fn has_changed(&self) -> bool {
        self.change_pending().unwrap_or(false)
    }

    pub(crate) fn change_pending(&self) -> Option<bool> {
        self.waiter()
            .as_ref()
            .map(|waiter| waiter.change.pending.load(Ordering::Acquire))
    }

    pub(crate) fn disarm(&self) {
        *self.waiter() = None;
    }

    #[cfg(test)]
    pub(crate) fn wait(&self, timeout: std::time::Duration) -> bool {
        let seen = self.0.signal.generation();
        if !self.has_changed() {
            self.0
                .signal
                .wait_after(seen, Some(std::time::Instant::now() + timeout));
        }
        self.has_changed()
    }

    fn waiter(&self) -> MutexGuard<'_, Option<OutputWaiter>> {
        self.0
            .waiter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestOutputWatch(Arc<OutputWatch>);

#[cfg(test)]
impl TestOutputWatch {
    pub(crate) fn arm(&self, slot: &OutputWaitSlot) {
        slot.arm(&self.0);
    }

    pub(crate) fn notify(&self) {
        self.0.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const LONG: Duration = Duration::from_secs(2);

    #[test]
    fn viewport_changes_and_last_disarm_invalidate_same_revision_reads() {
        let watch = Arc::new(OutputWatch::default());
        let options = OutputReadOptions {
            source: ReadSource::Visible,
            format: ReadFormat::Text,
            lines: None,
        };
        let read = |text: &str| {
            watch.read(
                0,
                options,
                || false,
                || TerminalReadSnapshot {
                    text: text.to_owned(),
                    truncated: false,
                },
            )
        };

        let before = read("before scroll");
        watch.viewport_changed();
        let slot = OutputWaitSlot::default();
        slot.arm(&watch);
        let after = read("after scroll");
        assert_ne!(before.text, after.text);
        assert!(Arc::ptr_eq(&after, &read("not extracted")));
        drop(slot);
        assert_eq!(read("new wait").text, "new wait");
    }

    #[test]
    fn output_after_the_armed_read_ends_the_wait() {
        let watch = Arc::new(OutputWatch::default());
        let slot = OutputWaitSlot::default();
        slot.arm(&watch);
        assert!(!slot.wait(Duration::from_millis(1)));

        // Between the read and the wait.
        watch.notify();
        assert!(slot.wait(LONG));

        // During the wait.
        slot.arm(&watch);
        let writer = Arc::clone(&watch);
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            writer.notify();
        });
        assert!(slot.wait(LONG));
        thread.join().unwrap();
    }

    #[test]
    fn rearming_one_slot_does_not_consume_another_slots_change() {
        let watch = Arc::new(OutputWatch::default());
        let first = OutputWaitSlot::default();
        let second = OutputWaitSlot::default();
        first.arm(&watch);
        second.arm(&watch);

        watch.notify();
        assert!(first.has_changed());
        first.arm(&watch);
        assert!(!first.has_changed());
        assert!(second.has_changed());
    }

    #[test]
    fn a_replaced_pane_runtime_moves_the_waiter_and_dropping_the_slot_releases_it() {
        let old = Arc::new(OutputWatch::default());
        let new = Arc::new(OutputWatch::default());
        let slot = OutputWaitSlot::default();
        slot.arm(&old);
        slot.arm(&new);
        old.notify();
        assert!(!slot.wait(Duration::from_millis(1)));
        new.notify();
        assert!(slot.wait(LONG));
        assert_eq!(old.waiters.load(Ordering::Relaxed), 0);
        assert_eq!(new.waiters.load(Ordering::Relaxed), 1);
        drop(slot);
        assert_eq!(new.waiters.load(Ordering::Relaxed), 0);
    }
}
