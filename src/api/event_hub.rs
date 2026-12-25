use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::api::schema::{EventData, EventEnvelope, EventKind};
use crate::ipc::WaitSignal;

pub(super) type RetainedEvent = (u64, Arc<EventEnvelope>);

#[derive(Clone, Default)]
pub struct EventHub {
    inner: std::sync::Arc<EventHubInner>,
}

#[derive(Default)]
struct EventHubInner {
    state: std::sync::Mutex<EventHubState>,
    pane_status_revision: Arc<AtomicU64>,
    pane_layout_revision: AtomicU64,
}

#[derive(Default)]
struct EventHubState {
    next_sequence: u64,
    events: Vec<RetainedEvent>,
    agent_waiters: HashMap<String, AgentWaiters>,
    listeners: Vec<Arc<WaitSignal>>,
    layout_listeners: Vec<Arc<WaitSignal>>,
}

impl EventHubState {
    /// Sequences are appended in increasing order, so newer events are a suffix.
    fn after(&self, sequence: u64) -> &[RetainedEvent] {
        if sequence >= self.next_sequence {
            return &[];
        }
        let start = self
            .events
            .partition_point(|(event_sequence, _)| *event_sequence <= sequence);
        &self.events[start..]
    }
}

pub(super) struct EventHistory<'a> {
    pub(super) sequence: u64,
    pub(super) oldest_cursor: u64,
    pub(super) events: &'a [RetainedEvent],
}

#[derive(Default)]
struct AgentWaiters {
    latest: Arc<AtomicU64>,
    listeners: Vec<Arc<WaitSignal>>,
}

pub(super) struct AgentEventReader<'a> {
    hub: &'a EventHub,
    pane_id: &'a str,
    latest: Arc<AtomicU64>,
    signal: &'a Arc<WaitSignal>,
}

pub(super) struct EventListener<'a> {
    hub: &'a EventHub,
    signal: &'a Arc<WaitSignal>,
    layout_only: bool,
}

fn remove_listener(listeners: &mut Vec<Arc<WaitSignal>>, signal: &Arc<WaitSignal>) {
    if let Some(index) = listeners
        .iter()
        .position(|other| Arc::ptr_eq(other, signal))
    {
        listeners.swap_remove(index);
    }
}

impl Drop for EventListener<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.hub.inner.state.lock() {
            let listeners = if self.layout_only {
                &mut state.layout_listeners
            } else {
                &mut state.listeners
            };
            remove_listener(listeners, self.signal);
        }
    }
}

fn agent_event_pane(event: &EventData) -> Option<&str> {
    match event {
        EventData::PaneAgentDetected { pane_id, .. }
        | EventData::PaneAgentStatusChanged { pane_id, .. }
        | EventData::PaneClosed { pane_id, .. }
        | EventData::PaneExited { pane_id, .. } => Some(pane_id),
        EventData::PaneUpdated { pane } => Some(&pane.pane_id),
        EventData::PaneMoved {
            previous_pane_id, ..
        } => Some(previous_pane_id),
        _ => None,
    }
}

impl AgentEventReader<'_> {
    pub(super) fn events_after(&self, sequence: &mut u64) -> Vec<RetainedEvent> {
        if self.latest.load(Ordering::Acquire) <= *sequence {
            return Vec::new();
        }
        self.hub
            .with_history(*sequence, |history| {
                *sequence = history.sequence;
                history
                    .events
                    .iter()
                    .filter(|(_, event)| agent_event_pane(&event.data) == Some(self.pane_id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Drop for AgentEventReader<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.hub.inner.state.lock() {
            if let Some(waiters) = state.agent_waiters.get_mut(self.pane_id) {
                remove_listener(&mut waiters.listeners, self.signal);
                if waiters.listeners.is_empty() {
                    state.agent_waiters.remove(self.pane_id);
                }
            }
        }
    }
}

impl EventHub {
    const MAX_EVENTS: usize = 512;

    pub fn push(&self, event: crate::api::schema::EventEnvelope) {
        let Ok(mut state) = self.inner.state.lock() else {
            return;
        };
        let layout_changed = matches!(
            event.event,
            EventKind::LayoutUpdated
                | EventKind::PaneCreated
                | EventKind::PaneClosed
                | EventKind::PaneMoved
                | EventKind::PaneExited
                | EventKind::TabClosed
                | EventKind::TabMoved
                | EventKind::WorkspaceClosed
        );
        if layout_changed {
            self.inner
                .pane_layout_revision
                .fetch_add(1, Ordering::Release);
        }
        if layout_changed
            || matches!(
                event.event,
                EventKind::PaneUpdated
                    | EventKind::PaneAgentDetected
                    | EventKind::TabFocused
                    | EventKind::WorkspaceFocused
            )
        {
            self.inner
                .pane_status_revision
                .fetch_add(1, Ordering::Release);
        }
        state.next_sequence += 1;
        let sequence = state.next_sequence;
        if !state.agent_waiters.is_empty() {
            if let Some(waiters) =
                agent_event_pane(&event.data).and_then(|pane_id| state.agent_waiters.get(pane_id))
            {
                waiters.latest.store(sequence, Ordering::Release);
                for signal in &waiters.listeners {
                    signal.notify();
                }
            }
        }
        state.events.push((sequence, Arc::new(event)));
        let overflow = state.events.len().saturating_sub(Self::MAX_EVENTS);
        if overflow > 0 {
            state.events.drain(0..overflow);
        }
        for signal in &state.listeners {
            signal.notify();
        }
        if layout_changed {
            for signal in &state.layout_listeners {
                signal.notify();
            }
        }
    }

    pub(crate) fn pane_status_revision_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.inner.pane_status_revision)
    }

    pub(super) fn pane_status_revision(&self) -> u64 {
        self.inner.pane_status_revision.load(Ordering::Acquire)
    }

    pub(super) fn pane_layout_revision(&self) -> u64 {
        self.inner.pane_layout_revision.load(Ordering::Acquire)
    }

    pub(super) fn listen<'a>(
        &'a self,
        signal: &'a Arc<WaitSignal>,
        layout_only: bool,
    ) -> EventListener<'a> {
        if let Ok(mut state) = self.inner.state.lock() {
            let listeners = if layout_only {
                &mut state.layout_listeners
            } else {
                &mut state.listeners
            };
            listeners.push(Arc::clone(signal));
        }
        EventListener {
            hub: self,
            signal,
            layout_only,
        }
    }

    pub(super) fn with_history<T>(
        &self,
        sequence: u64,
        read: impl FnOnce(EventHistory<'_>) -> T,
    ) -> Option<T> {
        let state = self.inner.state.lock().ok()?;
        Some(read(EventHistory {
            sequence: state.next_sequence,
            oldest_cursor: state.events.first().map_or(0, |(first, _)| first - 1),
            events: state.after(sequence),
        }))
    }

    #[cfg(test)]
    pub fn events_after(&self, sequence: u64) -> Vec<(u64, EventEnvelope)> {
        self.with_history(sequence, |history| {
            history
                .events
                .iter()
                .map(|(sequence, event)| (*sequence, event.as_ref().clone()))
                .collect()
        })
        .unwrap_or_default()
    }

    pub(super) fn agent_events<'a>(
        &'a self,
        pane_id: &'a str,
        signal: &'a Arc<WaitSignal>,
    ) -> AgentEventReader<'a> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let latest = if let Some(waiters) = state.agent_waiters.get_mut(pane_id) {
            waiters.listeners.push(Arc::clone(signal));
            Arc::clone(&waiters.latest)
        } else {
            let sequence = state
                .events
                .iter()
                .rev()
                .find(|(_, event)| agent_event_pane(&event.data) == Some(pane_id))
                .map_or(0, |(sequence, _)| *sequence);
            let latest = Arc::new(AtomicU64::new(sequence));
            state.agent_waiters.insert(
                pane_id.to_owned(),
                AgentWaiters {
                    latest: Arc::clone(&latest),
                    listeners: vec![Arc::clone(signal)],
                },
            );
            latest
        };
        AgentEventReader {
            hub: self,
            pane_id,
            latest,
            signal,
        }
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
        let checked = |sequence| {
            hub.with_history(sequence, |history| {
                (sequence >= history.oldest_cursor).then(|| {
                    history
                        .events
                        .iter()
                        .map(|(sequence, _)| *sequence)
                        .collect::<Vec<_>>()
                })
            })
            .unwrap()
        };
        assert!(checked(0).unwrap().is_empty());
        for _ in 0..EventHub::MAX_EVENTS {
            hub.push(event());
        }
        assert_eq!(checked(0).unwrap().len(), EventHub::MAX_EVENTS);
        hub.push(event());
        assert_eq!(checked(0), None);
        let retained = checked(1).unwrap();
        assert_eq!(retained.len(), EventHub::MAX_EVENTS);
        assert_eq!(retained.first(), Some(&2));
        let current = hub.current_sequence();
        assert_eq!(retained.last(), Some(&current));
        assert_eq!(checked(current - 2).unwrap(), vec![current - 1, current]);
        assert!(checked(current).unwrap().is_empty());
    }

    #[test]
    fn agent_reader_replays_setup_and_only_observes_its_pane() {
        let hub = EventHub::default();
        let closed = |pane_id: &str| EventEnvelope {
            event: EventKind::PaneClosed,
            data: EventData::PaneClosed {
                pane_id: pane_id.into(),
                workspace_id: "w1".into(),
            },
        };
        let mut sequence = hub.current_sequence();
        hub.push(closed("wanted"));
        let first_signal = Arc::new(WaitSignal::default());
        let second_signal = Arc::new(WaitSignal::default());
        let reader = hub.agent_events("wanted", &first_signal);
        let second = hub.agent_events("wanted", &second_signal);
        let seen = first_signal.generation();
        hub.push(closed("other"));
        hub.push(event());
        assert_eq!(first_signal.generation(), seen);
        let batch = reader.events_after(&mut sequence);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].0, 1);

        drop(reader);
        hub.push(closed("other"));
        assert!(second.events_after(&mut sequence).is_empty());
        let seen = second_signal.generation();
        hub.push(closed("wanted"));
        assert_ne!(second_signal.generation(), seen);
        assert_eq!(second.events_after(&mut sequence)[0].0, 5);
    }

    #[test]
    fn waiter_wakes_for_a_push_and_skips_waiting_for_one_it_missed() {
        let hub = EventHub::default();
        let signal = Arc::new(WaitSignal::default());
        let listener = hub.listen(&signal, false);
        let seen = signal.generation();
        hub.push(event());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        signal.wait_after(seen, Some(deadline));
        assert!(std::time::Instant::now() < deadline);
        assert_eq!(hub.events_after(0).len(), 1);

        drop(listener);
        let seen = signal.generation();
        hub.push(event());
        assert_eq!(signal.generation(), seen);
    }

    #[test]
    fn checked_history_reports_unavailable_instead_of_empty_after_poison() {
        let hub = EventHub::default();
        assert!(std::panic::catch_unwind(|| {
            let _guard = hub.inner.state.lock().unwrap();
            panic!("poison the test event history");
        })
        .is_err());
        assert_eq!(hub.with_history(0, |history| history.events.len()), None);
    }
}
