//! Wakes API waiters when a pane receives output, without costing panes nobody waits on.

use std::sync::{
    atomic::{fence, AtomicUsize, Ordering},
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
        // Pairs with the registration in `OutputWaiter::new`: either this load sees the
        // waiter, or the waiter's following read sees the output.
        fence(Ordering::SeqCst);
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
        fence(Ordering::SeqCst);
        let seen = *watch.generation();
        Self { watch, seen }
    }
}

impl Drop for OutputWaiter {
    fn drop(&mut self) {
        self.watch.waiters.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Carried by a passive read: the app arms it with the pane's watch before reading, and
/// the requesting thread then waits for output newer than that read.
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
