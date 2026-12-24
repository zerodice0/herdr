use std::collections::{BTreeSet, HashMap};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, LazyLock, Mutex, Weak,
};
use std::time::Duration;

use tokio::runtime::{Handle, Id};
use tokio::sync::Notify;
use tokio::time::Instant;

pub(super) const QUIET_SAMPLE: Duration = Duration::from_secs(2);
pub(super) type ForegroundGroupProbe = Arc<dyn Fn(u32) -> Option<u32> + Send + Sync>;

#[derive(Default)]
pub(super) struct DetectionActivity {
    content: AtomicU64,
    input: AtomicU64,
    report: AtomicU64,
    output_ready: Notify,
    cadence_requested: Notify,
    exit_ready: Notify,
    exited: AtomicBool,
}

impl DetectionActivity {
    pub(super) fn load(&self, order: Ordering) -> u64 {
        self.content.load(order)
    }

    pub(super) fn content_changed(&self) {
        self.content.fetch_add(1, Ordering::Release);
        self.output_ready.notify_one();
    }

    pub(super) fn input_written(&self) {
        self.input.fetch_add(1, Ordering::Release);
        self.cadence_requested.notify_one();
    }

    pub(super) fn agent_reported(&self) {
        self.report.fetch_add(1, Ordering::Release);
        self.cadence_requested.notify_one();
    }

    pub(super) fn input_callback(self: &Arc<Self>, enabled: bool) -> Option<Box<dyn Fn() + Send>> {
        (enabled && cfg!(unix)).then(|| {
            let activity = self.clone();
            let callback: Box<dyn Fn() + Send> = Box::new(move || activity.input_written());
            callback
        })
    }

    pub(super) fn input_epoch(&self) -> u64 {
        self.input.load(Ordering::Acquire)
    }

    fn request_epoch(&self) -> (u64, u64) {
        (self.input_epoch(), self.report.load(Ordering::Acquire))
    }

    pub(super) fn epoch(&self) -> (u64, (u64, u64)) {
        (self.load(Ordering::Acquire), self.request_epoch())
    }

    pub(super) async fn output_changed(&self, previous: u64) {
        loop {
            let notified = self.output_ready.notified();
            if self.load(Ordering::Acquire) != previous {
                return;
            }
            notified.await;
        }
    }

    pub(super) async fn cadence_requested(&self, previous: (u64, u64)) {
        loop {
            let notified = self.cadence_requested.notified();
            if self.request_epoch() != previous {
                return;
            }
            notified.await;
        }
    }

    pub(super) fn child_exited(&self) {
        self.exited.store(true, Ordering::Release);
        self.exit_ready.notify_one();
    }

    pub(super) async fn exit_notified(&self) {
        if !self.exited() {
            self.exit_ready.notified().await;
        }
    }

    pub(super) fn exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }
}

#[derive(Default)]
pub(super) struct TimerSignal {
    fired: AtomicU64,
    ready: Notify,
}

impl TimerSignal {
    fn fire(&self, id: u64) {
        self.fired.fetch_max(id, Ordering::Release);
        self.ready.notify_one();
    }
}

struct DueSample {
    id: u64,
    idle_shell: Option<(u32, ForegroundGroupProbe)>,
    still_idle: bool,
}

struct Scheduled {
    deadline: Instant,
    signal: Arc<TimerSignal>,
    // A known idle shell need not wake its detection task unless the kernel
    // reports a foreground change. Other quiet panes just use the shared tick.
    idle_shell: Option<(u32, ForegroundGroupProbe)>,
}

#[derive(Default)]
struct Queue {
    next_id: u64,
    deadlines: BTreeSet<(Instant, u64)>,
    entries: HashMap<u64, Scheduled>,
}

pub(super) struct DetectionTimer {
    origin: Instant,
    queue: Mutex<Queue>,
    changed: Notify,
    #[cfg(test)]
    ticks: AtomicU64,
}

impl DetectionTimer {
    pub(super) fn for_runtime() -> Arc<Self> {
        static TIMERS: LazyLock<Mutex<HashMap<Id, Weak<DetectionTimer>>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        let mut timers = TIMERS.lock().unwrap_or_else(|err| err.into_inner());
        let runtime = Handle::current();
        if let Some(timer) = timers.get(&runtime.id()).and_then(Weak::upgrade) {
            return timer;
        }
        timers.retain(|_, timer| timer.strong_count() != 0);
        let timer = Arc::new(Self {
            origin: Instant::now(),
            queue: Mutex::new(Queue::default()),
            changed: Notify::new(),
            #[cfg(test)]
            ticks: AtomicU64::new(0),
        });
        timers.insert(runtime.id(), Arc::downgrade(&timer));
        runtime.spawn(timer.clone().run());
        timer
    }

    fn quiet_deadline(&self, now: Instant) -> Instant {
        let elapsed = now.duration_since(self.origin);
        let remainder = Duration::new(
            elapsed.as_secs() % QUIET_SAMPLE.as_secs(),
            elapsed.subsec_nanos(),
        );
        now + (QUIET_SAMPLE - remainder)
    }

    pub(super) fn arm(
        &self,
        signal: &Arc<TimerSignal>,
        delay: Duration,
        idle_shell: Option<(u32, ForegroundGroupProbe)>,
    ) -> DetectionDeadline<'_> {
        let now = Instant::now();
        let deadline = if delay == QUIET_SAMPLE {
            self.quiet_deadline(now)
        } else {
            now + delay
        };
        let mut queue = self.queue.lock().unwrap_or_else(|err| err.into_inner());
        queue.next_id += 1;
        let id = queue.next_id;
        let first = queue
            .deadlines
            .first()
            .is_none_or(|&(time, _)| deadline < time);
        queue.entries.insert(
            id,
            Scheduled {
                deadline,
                signal: signal.clone(),
                idle_shell,
            },
        );
        queue.deadlines.insert((deadline, id));
        drop(queue);
        if first {
            self.changed.notify_one();
        }
        DetectionDeadline {
            timer: self,
            signal: signal.clone(),
            id,
        }
    }

    async fn run(self: Arc<Self>) {
        let mut due = Vec::new();
        loop {
            let first = self
                .queue
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .deadlines
                .first()
                .copied();
            if let Some((deadline, _)) = first {
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => {}
                    _ = self.changed.notified() => continue,
                }
            } else {
                self.changed.notified().await;
                continue;
            }
            let now = Instant::now();
            {
                let mut queue = self.queue.lock().unwrap_or_else(|err| err.into_inner());
                while let Some(&(deadline, id)) = queue.deadlines.first() {
                    if deadline > now {
                        break;
                    }
                    queue.deadlines.pop_first();
                    if let Some(entry) = queue.entries.get(&id) {
                        due.push(DueSample {
                            id,
                            idle_shell: entry.idle_shell.clone(),
                            still_idle: false,
                        });
                    }
                }
            }
            if due.is_empty() {
                continue;
            }
            #[cfg(test)]
            self.ticks.fetch_add(1, Ordering::Relaxed);
            for sample in &mut due {
                sample.still_idle = sample
                    .idle_shell
                    .take()
                    .is_some_and(|(pid, probe)| probe(pid) == Some(pid));
            }
            let quiet_deadline = self.quiet_deadline(Instant::now());
            let mut queue = self.queue.lock().unwrap_or_else(|err| err.into_inner());
            for DueSample { id, still_idle, .. } in due.drain(..) {
                if still_idle {
                    if let Some(entry) = queue.entries.get_mut(&id) {
                        entry.deadline = quiet_deadline;
                        queue.deadlines.insert((quiet_deadline, id));
                    }
                } else if let Some(entry) = queue.entries.remove(&id) {
                    entry.signal.fire(id);
                }
            }
        }
    }
}

pub(super) struct DetectionDeadline<'a> {
    timer: &'a DetectionTimer,
    signal: Arc<TimerSignal>,
    id: u64,
}

impl DetectionDeadline<'_> {
    /// Both deadlines signal the same wait. An earlier, stable shell sample
    /// still does not signal; only the normal check or a real change can win.
    pub(super) fn schedule_normal_check(&self, delay: Duration) -> DetectionDeadline<'_> {
        self.timer.arm(&self.signal, delay, None)
    }

    pub(super) async fn fired(&self) {
        loop {
            let notified = self.signal.ready.notified();
            if self.signal.fired.load(Ordering::Acquire) >= self.id {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for DetectionDeadline<'_> {
    fn drop(&mut self) {
        let mut queue = self
            .timer
            .queue
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(entry) = queue.entries.remove(&self.id) {
            let key = (entry.deadline, self.id);
            let first = queue.deadlines.first() == Some(&key);
            queue.deadlines.remove(&key);
            drop(queue);
            if first {
                self.timer.changed.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn idle_shells_share_five_samples_in_ten_seconds_and_only_wake_on_change() {
        const PANES: u32 = 200;
        let timer = DetectionTimer::for_runtime();
        let probes = Arc::new(AtomicU64::new(0));
        let foreground_one = Arc::new(AtomicU64::new(1));
        let probe: ForegroundGroupProbe = {
            let probes = probes.clone();
            let foreground_one = foreground_one.clone();
            Arc::new(move |pid| {
                probes.fetch_add(1, Ordering::Relaxed);
                Some(if pid == 1 {
                    foreground_one.load(Ordering::Relaxed) as u32
                } else {
                    pid
                })
            })
        };
        let signals: Vec<_> = (1..=PANES)
            .map(|_| Arc::new(TimerSignal::default()))
            .collect();
        let deadlines: Vec<_> = (1..=PANES)
            .zip(&signals)
            .map(|(pid, signal)| timer.arm(signal, QUIET_SAMPLE, Some((pid, probe.clone()))))
            .collect();

        tokio::time::sleep(Duration::from_secs(10) + Duration::from_millis(1)).await;
        assert_eq!(timer.ticks.load(Ordering::Relaxed), 5);
        assert_eq!(probes.load(Ordering::Relaxed), 5 * u64::from(PANES));
        assert!(signals
            .iter()
            .all(|signal| signal.fired.load(Ordering::Relaxed) == 0));

        foreground_one.store(701, Ordering::Relaxed);
        tokio::time::timeout(QUIET_SAMPLE, deadlines[0].fired())
            .await
            .expect("silent foreground change wakes detection within one sample");
        assert_eq!(timer.ticks.load(Ordering::Relaxed), 6);
        assert_eq!(probes.load(Ordering::Relaxed), 6 * u64::from(PANES));
        assert!(signals[1..]
            .iter()
            .all(|signal| signal.fired.load(Ordering::Relaxed) == 0));
    }

    #[tokio::test(start_paused = true)]
    async fn fast_release_deadline_preempts_the_quiet_sample() {
        let timer = DetectionTimer::for_runtime();
        let quiet_signal = Arc::new(TimerSignal::default());
        let fast_signal = Arc::new(TimerSignal::default());
        let _quiet = timer.arm(&quiet_signal, QUIET_SAMPLE, None);
        tokio::task::yield_now().await;

        let started = Instant::now();
        let release = Duration::from_millis(50);
        timer.arm(&fast_signal, release, None).fired().await;
        assert!(started.elapsed() < release + Duration::from_millis(2));
        assert_eq!(timer.ticks.load(Ordering::Relaxed), 1);
        assert_eq!(quiet_signal.fired.load(Ordering::Relaxed), 0);
    }
}
