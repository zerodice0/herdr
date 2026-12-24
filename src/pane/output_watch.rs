//! Signals API readers when a pane's output or viewport changes.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Condvar, Mutex, MutexGuard,
};
use std::time::Duration;

/// Per-pane output notification. With no waiter, a notification is one atomic load.
#[derive(Debug, Default)]
pub(crate) struct OutputWatch {
    waiters: AtomicUsize,
    generation: Mutex<u64>,
    changed: Condvar,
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
        *self.generation() += 1;
        self.changed.notify_all();
    }

    fn generation(&self) -> MutexGuard<'_, u64> {
        self.generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[derive(Debug)]
struct OutputWaiter {
    watch: Arc<OutputWatch>,
    seen: u64,
}

impl OutputWaiter {
    fn new(watch: Arc<OutputWatch>) -> Self {
        watch.waiters.fetch_add(1, Ordering::Relaxed);
        let seen = *watch.generation();
        Self { watch, seen }
    }
}

impl Drop for OutputWaiter {
    fn drop(&mut self) {
        self.watch.waiters.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The app arms this before taking a snapshot, so one reader cannot consume
/// another reader's notifications.
#[derive(Debug, Clone, Default)]
pub(crate) struct OutputWaitSlot(Arc<Mutex<Option<OutputWaiter>>>);

impl PartialEq for OutputWaitSlot {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for OutputWaitSlot {}

impl OutputWaitSlot {
    pub(super) fn arm(&self, watch: &Arc<OutputWatch>) {
        let mut slot = self.waiter();
        match slot.as_mut() {
            Some(waiter) if Arc::ptr_eq(&waiter.watch, watch) => {
                waiter.seen = *watch.generation();
            }
            _ => *slot = Some(OutputWaiter::new(Arc::clone(watch))),
        }
    }

    pub(crate) fn has_changed(&self) -> bool {
        self.change_pending().unwrap_or(false)
    }

    pub(crate) fn change_pending(&self) -> Option<bool> {
        self.waiter()
            .as_ref()
            .map(|waiter| *waiter.watch.generation() != waiter.seen)
    }

    pub(crate) fn disarm(&self) {
        *self.waiter() = None;
    }

    /// Returns whether output arrived after the armed read, waiting up to `timeout`.
    pub(crate) fn wait(&self, timeout: Duration) -> bool {
        let slot = self.waiter();
        let Some(waiter) = slot.as_ref() else {
            drop(slot);
            std::thread::sleep(timeout);
            return false;
        };
        let generation = waiter.watch.generation();
        let (generation, _) = waiter
            .watch
            .changed
            .wait_timeout_while(generation, timeout, |generation| *generation == waiter.seen)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *generation != waiter.seen
    }

    fn waiter(&self) -> MutexGuard<'_, Option<OutputWaiter>> {
        self.0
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
    use super::*;

    const LONG: Duration = Duration::from_secs(30);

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
