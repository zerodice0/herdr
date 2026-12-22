#[derive(Clone, Default)]
pub struct EventHub {
    inner: std::sync::Arc<EventHubInner>,
}

#[derive(Default)]
struct EventHubInner {
    state: std::sync::Mutex<EventHubState>,
    pushed: std::sync::Condvar,
}

#[derive(Default)]
struct EventHubState {
    next_sequence: u64,
    events: Vec<(u64, crate::api::schema::EventEnvelope)>,
}

impl EventHubState {
    /// Sequences are appended in increasing order, so newer events are a suffix.
    fn after(&self, sequence: u64) -> &[(u64, crate::api::schema::EventEnvelope)] {
        let start = self
            .events
            .partition_point(|(event_sequence, _)| *event_sequence <= sequence);
        &self.events[start..]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EventHistoryError {
    Lost,
    Unavailable,
}

impl EventHub {
    const MAX_EVENTS: usize = 512;

    pub fn push(&self, event: crate::api::schema::EventEnvelope) {
        let Ok(mut state) = self.inner.state.lock() else {
            return;
        };
        state.next_sequence += 1;
        let sequence = state.next_sequence;
        state.events.push((sequence, event));
        let overflow = state.events.len().saturating_sub(Self::MAX_EVENTS);
        if overflow > 0 {
            state.events.drain(0..overflow);
        }
        drop(state);
        self.inner.pushed.notify_all();
    }

    /// Blocks until an event newer than `sequence` is pushed or `timeout` elapses.
    pub(super) fn wait_after(&self, sequence: u64, timeout: std::time::Duration) {
        let Ok(state) = self.inner.state.lock() else {
            // Keep callers on their polling cadence when the history is unusable.
            std::thread::sleep(timeout);
            return;
        };
        let _ = self
            .inner
            .pushed
            .wait_timeout_while(state, timeout, |state| state.next_sequence <= sequence);
    }

    pub fn events_after(&self, sequence: u64) -> Vec<(u64, crate::api::schema::EventEnvelope)> {
        let Ok(state) = self.inner.state.lock() else {
            return Vec::new();
        };
        state.after(sequence).to_vec()
    }

    pub(super) fn events_after_checked(
        &self,
        sequence: u64,
    ) -> Result<Vec<(u64, crate::api::schema::EventEnvelope)>, EventHistoryError> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| EventHistoryError::Unavailable)?;
        if state
            .events
            .first()
            .is_some_and(|(first, _)| sequence < first.saturating_sub(1))
        {
            return Err(EventHistoryError::Lost);
        }
        Ok(state.after(sequence).to_vec())
    }

    pub fn current_sequence(&self) -> u64 {
        let Ok(state) = self.inner.state.lock() else {
            return 0;
        };
        state.next_sequence
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::{EventData, EventEnvelope, EventKind};

    fn event() -> EventEnvelope {
        EventEnvelope {
            event: EventKind::WorkspaceFocused,
            data: EventData::WorkspaceFocused {
                workspace_id: "workspace_1".into(),
            },
        }
    }

    #[test]
    fn checked_history_distinguishes_retained_boundary_from_lost_events() {
        let hub = EventHub::default();
        assert!(hub.events_after_checked(0).unwrap().is_empty());
        for _ in 0..EventHub::MAX_EVENTS {
            hub.push(event());
        }
        assert_eq!(
            hub.events_after_checked(0).unwrap().len(),
            EventHub::MAX_EVENTS
        );
        hub.push(event());
        assert_eq!(hub.events_after_checked(0), Err(EventHistoryError::Lost));
        let retained = hub.events_after_checked(1).unwrap();
        assert_eq!(retained.len(), EventHub::MAX_EVENTS);
        assert_eq!(retained.first().unwrap().0, 2);
        assert_eq!(retained.last().unwrap().0, hub.current_sequence());
        assert!(hub
            .events_after_checked(hub.current_sequence())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn waiter_wakes_for_a_push_and_skips_waiting_for_one_it_missed() {
        let hub = EventHub::default();
        let long = std::time::Duration::from_secs(30);
        let seen = hub.current_sequence();
        let pusher = hub.clone();
        let started = std::time::Instant::now();
        let thread = std::thread::spawn(move || pusher.push(event()));
        // Whether the push lands before or during the wait, neither side may time out.
        hub.wait_after(seen, long);
        thread.join().unwrap();
        assert!(started.elapsed() < long);
        assert_eq!(hub.events_after(seen).len(), 1);

        let seen = hub.current_sequence();
        hub.wait_after(seen, std::time::Duration::from_millis(1));
        assert!(hub.events_after(seen).is_empty());
    }

    #[test]
    fn checked_history_reports_unavailable_instead_of_empty_after_poison() {
        let hub = EventHub::default();
        assert!(std::panic::catch_unwind(|| {
            let _guard = hub.inner.state.lock().unwrap();
            panic!("poison the test event history");
        })
        .is_err());
        assert_eq!(
            hub.events_after_checked(0),
            Err(EventHistoryError::Unavailable)
        );
    }
}
