use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::Regex;

use crate::api::schema::{
    ErrorBody, ErrorResponse, EventData, EventEnvelope, EventKind, Method,
    PaneAgentStatusChangedEvent, PaneOutputMatchedEvent, PaneReadParams, PaneScrollChangedEvent,
    PaneScrollInfo, ReadIntent, Request, Subscription, SubscriptionEventData,
    SubscriptionEventEnvelope, SubscriptionEventKind,
};
use crate::api::server::{
    dispatch_to_app_with_timeout, dispatch_watched_read, APP_RESPONSE_TIMEOUT,
};
use crate::api::{ApiRequestSender, EventHub, WatchedPaneRead};
use crate::ipc::WaitSignal;
use crate::pane::OutputWaitSlot;

pub(super) fn output_match_read_source(
    source: &crate::api::schema::ReadSource,
) -> crate::api::schema::ReadSource {
    match source {
        crate::api::schema::ReadSource::Recent => crate::api::schema::ReadSource::RecentUnwrapped,
        other => *other,
    }
}

pub(super) fn match_output<'a>(
    text: &'a str,
    matcher: &crate::api::schema::OutputMatch,
    regex: Option<&Regex>,
) -> Option<&'a str> {
    match matcher {
        crate::api::schema::OutputMatch::Substring { value } => {
            text.lines().find(|line| line.contains(value))
        }
        crate::api::schema::OutputMatch::Regex { .. } => {
            regex.and_then(|re| text.lines().find(|line| re.is_match(line)))
        }
    }
}

pub(super) struct ActiveOutputMatchedSubscription {
    pane_id: String,
    source: crate::api::schema::ReadSource,
    lines: Option<u32>,
    matcher: crate::api::schema::OutputMatch,
    regex: Option<Regex>,
    strip_ansi: bool,
    currently_matching: bool,
    output: OutputWaitSlot,
    initial_read: Option<WatchedPaneRead>,
    retry_read: bool,
    request_prefix: String,
}

pub(super) struct ActiveAgentStatusChangedSubscription {
    pane_id: String,
    status_filter: Option<crate::api::schema::AgentStatus>,
    last_status: Option<crate::api::schema::AgentStatus>,
    last_presentation: Option<PanePresentationSnapshot>,
    last_sequence: u64,
    initial_event: Option<PaneAgentStatusChangedEvent>,
    sampled: SnapshotRevision,
    request_prefix: String,
}

pub(super) struct ActiveScrollChangedSubscription {
    pane_id: String,
    last_scroll: Option<PaneScrollInfo>,
    output: OutputWaitSlot,
    sampled: SnapshotRevision,
    retry_read: bool,
    request_prefix: String,
}

struct SnapshotRevision {
    revision: u64,
    safety_due: Instant,
}

impl SnapshotRevision {
    fn new(revision: u64) -> Self {
        Self {
            revision,
            safety_due: Instant::now() + Duration::from_secs(2),
        }
    }

    fn needs_sample(&self, revision: u64, safety_poll: bool) -> bool {
        self.revision != revision || (safety_poll && Instant::now() >= self.safety_due)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PanePresentationSnapshot {
    title: Option<String>,
    display_agent: Option<String>,
    state_labels: std::collections::HashMap<String, String>,
}

impl PanePresentationSnapshot {
    fn from(pane: &crate::api::schema::PaneInfo) -> Self {
        Self {
            title: pane.title.clone(),
            display_agent: pane.display_agent.clone(),
            state_labels: pane.state_labels.clone(),
        }
    }

    fn from_event(
        title: &Option<String>,
        display_agent: &Option<String>,
        state_labels: &std::collections::HashMap<String, String>,
    ) -> Self {
        Self {
            title: title.clone(),
            display_agent: display_agent.clone(),
            state_labels: state_labels.clone(),
        }
    }
}

pub(super) struct ActiveEventSubscription {
    event_kind: crate::api::schema::EventKind,
    last_sequence: u64,
}

pub(super) enum ActiveSubscription {
    Event(ActiveEventSubscription),
    OutputMatched(ActiveOutputMatchedSubscription),
    AgentStatusChanged(Box<ActiveAgentStatusChangedSubscription>),
    ScrollChanged(ActiveScrollChangedSubscription),
}

/// Routes one history suffix to the connection's filters. Only matching kinds
/// and panes get a shared handle; each filter retains its own start cursor.
pub(super) struct SubscriptionBatch {
    by_kind: HashMap<EventKind, Vec<usize>>,
    pending: Vec<Vec<Arc<EventEnvelope>>>,
    cursor: Option<u64>,
    boundary: Option<(u64, u64)>,
}

impl SubscriptionBatch {
    pub(super) fn new(subscriptions: &[ActiveSubscription]) -> Self {
        let mut by_kind = HashMap::<EventKind, Vec<usize>>::new();
        let mut cursor = None::<u64>;
        for (index, subscription) in subscriptions.iter().enumerate() {
            if let Some((kind, sequence)) = subscription.history_filter() {
                by_kind.entry(kind).or_default().push(index);
                cursor = Some(cursor.map_or(sequence, |other| other.min(sequence)));
            }
        }
        Self {
            by_kind,
            pending: vec![Vec::new(); subscriptions.len()],
            cursor,
            boundary: None,
        }
    }

    pub(super) fn has_history(&self) -> bool {
        self.cursor.is_some()
    }

    pub(super) fn collect(&mut self, subscriptions: &[ActiveSubscription], event_hub: &EventHub) {
        let Some(cursor) = self.cursor else {
            return;
        };
        self.boundary = event_hub.with_history(cursor, |history| {
            for (sequence, event) in history.events {
                let Some(indices) = self.by_kind.get(&event.event) else {
                    continue;
                };
                for &index in indices {
                    let subscription = &subscriptions[index];
                    if subscription.matches_history(history.oldest_cursor, *sequence, event) {
                        self.pending[index].push(Arc::clone(event));
                    }
                }
            }
            self.cursor = Some(history.sequence);
            (history.oldest_cursor, history.sequence)
        });
    }

    pub(super) fn poll(
        &mut self,
        index: usize,
        subscription: &mut ActiveSubscription,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
        sample_due: bool,
    ) -> Result<Vec<serde_json::Value>, ErrorBody> {
        if let Some((_, cursor)) = subscription.history_filter() {
            let (oldest, newest) = self.boundary.ok_or_else(history_unavailable)?;
            if cursor < oldest {
                return Err(events_lost());
            }
            match subscription {
                ActiveSubscription::Event(subscription) => subscription.last_sequence = newest,
                ActiveSubscription::AgentStatusChanged(subscription) => {
                    subscription.last_sequence = newest;
                }
                _ => {}
            }
        }

        let events = self.pending[index].drain(..);
        match subscription {
            ActiveSubscription::Event(_) => events
                .map(|event| serde_json::to_value(event.as_ref()).map_err(event_encoding_error))
                .collect(),
            ActiveSubscription::AgentStatusChanged(subscription) => {
                let mut matching = events
                    .filter_map(|event| subscription.event_from_history(&event))
                    .map(|event| serde_json::to_value(event).map_err(event_encoding_error))
                    .collect::<Result<Vec<_>, _>>()?;
                if matching.is_empty() && sample_due {
                    // Earlier subscriptions may have made app round trips since
                    // collect(). Replay this filter's suffix before its snapshot.
                    let missed = event_hub
                        .with_history(subscription.last_sequence, |history| {
                            if subscription.last_sequence < history.oldest_cursor {
                                return Err(events_lost());
                            }
                            subscription.last_sequence = history.sequence;
                            Ok(history
                                .events
                                .iter()
                                .filter(|(_, event)| subscription.is_history_target(event))
                                .map(|(_, event)| Arc::clone(event))
                                .collect::<Vec<_>>())
                        })
                        .ok_or_else(history_unavailable)??;
                    for event in missed {
                        if let Some(event) = subscription.event_from_history(&event) {
                            matching
                                .push(serde_json::to_value(event).map_err(event_encoding_error)?);
                        }
                    }
                    if matching.is_empty() {
                        if let Some(event) = subscription
                            .poll_snapshot(api_tx, event_hub, true)
                            .ok()
                            .flatten()
                        {
                            matching
                                .push(serde_json::to_value(event).map_err(event_encoding_error)?);
                        }
                    }
                }
                Ok(matching)
            }
            // Output and scroll subscriptions sample current state at their existing cadence.
            ActiveSubscription::OutputMatched(subscription) if sample_due => Ok(subscription
                .poll(api_tx)
                .and_then(|event| serde_json::to_value(event).ok())
                .into_iter()
                .collect()),
            ActiveSubscription::ScrollChanged(subscription) if sample_due => Ok(subscription
                .poll(api_tx, event_hub)
                .and_then(|event| serde_json::to_value(event).ok())
                .into_iter()
                .collect()),
            _ => Ok(Vec::new()),
        }
    }
}

impl ActiveSubscription {
    fn history_filter(&self) -> Option<(EventKind, u64)> {
        match self {
            Self::Event(subscription) => {
                Some((subscription.event_kind, subscription.last_sequence))
            }
            Self::AgentStatusChanged(subscription) => Some((
                EventKind::PaneAgentStatusChanged,
                subscription.last_sequence,
            )),
            _ => None,
        }
    }

    fn matches_history(&self, oldest: u64, sequence: u64, event: &EventEnvelope) -> bool {
        match self {
            Self::Event(subscription) => (oldest..sequence).contains(&subscription.last_sequence),
            Self::AgentStatusChanged(subscription) => {
                (oldest..sequence).contains(&subscription.last_sequence)
                    && subscription.is_history_target(event)
            }
            _ => false,
        }
    }

    pub(super) fn watches_layout(&self) -> bool {
        matches!(self, Self::ScrollChanged(_))
    }

    pub(super) fn needs_sample(&self, event_hub: &EventHub) -> bool {
        match self {
            Self::Event(_) => false,
            Self::OutputMatched(subscription) => {
                subscription.initial_read.is_some()
                    || subscription.retry_read
                    || subscription.output.has_changed()
            }
            Self::AgentStatusChanged(_) => true,
            Self::ScrollChanged(subscription) => {
                subscription.retry_read
                    || subscription.output.change_pending() != Some(false)
                    || subscription.sampled.revision != event_hub.pane_layout_revision()
            }
        }
    }

    pub(super) fn new(
        subscription: Subscription,
        request_id: &str,
        index: usize,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
        event_start_sequence: u64,
        output_signal: Option<&Arc<WaitSignal>>,
    ) -> Result<Self, ErrorResponse> {
        let output_wait =
            || output_signal.map_or_else(OutputWaitSlot::default, OutputWaitSlot::new);
        let event_subscription = |event_kind| {
            Self::Event(ActiveEventSubscription {
                event_kind,
                last_sequence: event_start_sequence,
            })
        };

        match subscription {
            Subscription::WorkspaceCreated {} => {
                Ok(event_subscription(EventKind::WorkspaceCreated))
            }
            Subscription::WorkspaceUpdated {} => {
                Ok(event_subscription(EventKind::WorkspaceUpdated))
            }
            Subscription::WorkspaceMetadataUpdated {} => {
                Ok(event_subscription(EventKind::WorkspaceMetadataUpdated))
            }
            Subscription::WorkspaceRenamed {} => {
                Ok(event_subscription(EventKind::WorkspaceRenamed))
            }
            Subscription::WorkspaceMoved {} => Ok(event_subscription(EventKind::WorkspaceMoved)),
            Subscription::WorkspaceReordered {} => {
                Ok(event_subscription(EventKind::WorkspaceReordered))
            }
            Subscription::WorkspaceClosed {} => Ok(event_subscription(EventKind::WorkspaceClosed)),
            Subscription::WorkspaceFocused {} => {
                Ok(event_subscription(EventKind::WorkspaceFocused))
            }
            Subscription::WorktreeCreated {} => Ok(event_subscription(EventKind::WorktreeCreated)),
            Subscription::WorktreeOpened {} => Ok(event_subscription(EventKind::WorktreeOpened)),
            Subscription::WorktreeRemoved {} => Ok(event_subscription(EventKind::WorktreeRemoved)),
            Subscription::TabCreated {} => Ok(event_subscription(EventKind::TabCreated)),
            Subscription::TabClosed {} => Ok(event_subscription(EventKind::TabClosed)),
            Subscription::TabFocused {} => Ok(event_subscription(EventKind::TabFocused)),
            Subscription::TabRenamed {} => Ok(event_subscription(EventKind::TabRenamed)),
            Subscription::TabMoved {} => Ok(event_subscription(EventKind::TabMoved)),
            Subscription::PaneCreated {} => Ok(event_subscription(EventKind::PaneCreated)),
            Subscription::PaneClosed {} => Ok(event_subscription(EventKind::PaneClosed)),
            Subscription::PaneUpdated {} => Ok(event_subscription(EventKind::PaneUpdated)),
            Subscription::PaneFocused {} => Ok(event_subscription(EventKind::PaneFocused)),
            Subscription::PaneMoved {} => Ok(event_subscription(EventKind::PaneMoved)),
            Subscription::PaneExited {} => Ok(event_subscription(EventKind::PaneExited)),
            Subscription::PaneAgentDetected {} => {
                Ok(event_subscription(EventKind::PaneAgentDetected))
            }
            Subscription::LayoutUpdated {} => Ok(event_subscription(EventKind::LayoutUpdated)),
            Subscription::PaneOutputMatched {
                pane_id,
                source,
                lines,
                r#match,
                strip_ansi,
            } => {
                let regex = match &r#match {
                    crate::api::schema::OutputMatch::Regex { value } => match Regex::new(value) {
                        Ok(regex) => Some(regex),
                        Err(err) => {
                            return Err(ErrorResponse {
                                id: request_id.to_string(),
                                error: ErrorBody {
                                    code: "invalid_regex".into(),
                                    message: err.to_string(),
                                },
                            });
                        }
                    },
                    crate::api::schema::OutputMatch::Substring { .. } => None,
                };

                let mut subscription = ActiveOutputMatchedSubscription {
                    pane_id,
                    source: output_match_read_source(&source),
                    lines,
                    matcher: r#match,
                    regex,
                    strip_ansi,
                    currently_matching: false,
                    output: output_wait(),
                    initial_read: None,
                    retry_read: false,
                    request_prefix: format!("{request_id}:sub:{index}"),
                };
                let probe = subscription.read("probe", api_tx)?;
                subscription.pane_id.clone_from(&probe.read.pane_id);
                subscription.initial_read = Some(probe);
                Ok(Self::OutputMatched(subscription))
            }
            Subscription::PaneAgentStatusChanged {
                pane_id,
                agent_status,
            } => {
                let last_sequence = event_hub.current_sequence();
                let revision = event_hub.pane_status_revision();
                let probe = pane_get(format!("{request_id}:sub:{index}:probe"), &pane_id, api_tx)?;
                let last_status = probe.agent_status;
                let last_presentation = PanePresentationSnapshot::from(&probe);
                let initial_event = agent_status
                    .is_some_and(|wanted| wanted == probe.agent_status)
                    .then_some(PaneAgentStatusChangedEvent {
                        pane_id: probe.pane_id.clone(),
                        workspace_id: probe.workspace_id,
                        agent_status: probe.agent_status,
                        agent: probe.agent,
                        title: probe.title,
                        display_agent: probe.display_agent,
                        state_labels: probe.state_labels,
                    });

                Ok(Self::AgentStatusChanged(Box::new(
                    ActiveAgentStatusChangedSubscription {
                        pane_id: probe.pane_id,
                        status_filter: agent_status,
                        last_status: Some(last_status),
                        last_presentation: Some(last_presentation),
                        last_sequence,
                        initial_event,
                        sampled: SnapshotRevision::new(revision),
                        request_prefix: format!("{request_id}:sub:{index}"),
                    },
                )))
            }
            Subscription::PaneScrollChanged { pane_id } => {
                let output = output_wait();
                let revision = event_hub.pane_layout_revision();
                let probe = scroll_watch(
                    format!("{request_id}:sub:{index}:probe"),
                    &pane_id,
                    api_tx,
                    &output,
                )?;

                Ok(Self::ScrollChanged(ActiveScrollChangedSubscription {
                    pane_id: probe.pane_id,
                    last_scroll: probe.scroll,
                    output,
                    sampled: SnapshotRevision::new(revision),
                    retry_read: false,
                    request_prefix: format!("{request_id}:sub:{index}"),
                }))
            }
        }
    }

    #[cfg(test)]
    fn poll(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
    ) -> Option<serde_json::Value> {
        self.poll_batch(api_tx, event_hub, true)
            .ok()?
            .into_iter()
            .next()
    }

    /// Retained status changes are checked every time, with app probes on cadence.
    pub(super) fn poll_for_wait(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
        sample_due: bool,
    ) -> Result<Option<SubscriptionEventEnvelope>, ErrorResponse> {
        match self {
            Self::AgentStatusChanged(subscription) => {
                subscription.poll_result(api_tx, event_hub, sample_due)
            }
            _ => Ok(None),
        }
    }

    #[cfg(test)]
    fn poll_batch(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
        sample_due: bool,
    ) -> Result<Vec<serde_json::Value>, ErrorBody> {
        let mut batch = SubscriptionBatch::new(std::slice::from_ref(self));
        batch.collect(std::slice::from_ref(self), event_hub);
        batch.poll(0, self, api_tx, event_hub, sample_due)
    }
}

fn history_unavailable() -> ErrorBody {
    ErrorBody {
        code: "server_unavailable".into(),
        message: "event history is unavailable".into(),
    }
}

fn events_lost() -> ErrorBody {
    ErrorBody {
        code: "events_lost".into(),
        message: "event subscription fell behind retained history; resubscribe and resync with session.snapshot".into(),
    }
}

fn event_encoding_error(error: serde_json::Error) -> ErrorBody {
    ErrorBody {
        code: "internal_error".into(),
        message: format!("failed to encode subscription event: {error}"),
    }
}

impl ActiveOutputMatchedSubscription {
    fn read(
        &self,
        suffix: &str,
        api_tx: &ApiRequestSender,
    ) -> Result<WatchedPaneRead, ErrorResponse> {
        dispatch_watched_read(
            format!("{}:{suffix}", self.request_prefix),
            PaneReadParams {
                pane_id: self.pane_id.clone(),
                source: self.source,
                lines: self.lines,
                format: crate::api::schema::ReadFormat::Text,
                strip_ansi: self.strip_ansi,
                intent: ReadIntent::Interactive,
            },
            &self.output,
            api_tx,
        )
    }

    fn poll(&mut self, api_tx: &ApiRequestSender) -> Option<SubscriptionEventEnvelope> {
        let initial = self.initial_read.take();
        let read = if std::mem::take(&mut self.retry_read) || self.output.has_changed() {
            match self.read("read", api_tx) {
                Ok(read) => read,
                Err(error) => {
                    if error.error.code == "pane_not_found" {
                        self.output.disarm();
                    } else {
                        // The app may have rearmed the slot even though we did not get a snapshot.
                        self.retry_read = true;
                    }
                    return None;
                }
            }
        } else {
            initial?
        };

        let matched_line = match_output(&read.snapshot.text, &self.matcher, self.regex.as_ref());
        match matched_line {
            Some(matched_line) => {
                if self.currently_matching {
                    return None;
                }
                self.currently_matching = true;
                Some(SubscriptionEventEnvelope {
                    event: SubscriptionEventKind::PaneOutputMatched,
                    data: SubscriptionEventData::PaneOutputMatched(PaneOutputMatchedEvent {
                        pane_id: read.read.pane_id.clone(),
                        matched_line: matched_line.to_owned(),
                        read: read.into_wire(),
                    }),
                })
            }
            None => {
                self.currently_matching = false;
                None
            }
        }
    }
}

impl ActiveAgentStatusChangedSubscription {
    #[cfg(test)]
    fn poll(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
    ) -> Option<SubscriptionEventEnvelope> {
        self.poll_result(api_tx, event_hub, true).ok().flatten()
    }

    fn poll_result(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
        sample_due: bool,
    ) -> Result<Option<SubscriptionEventEnvelope>, ErrorResponse> {
        let event = event_hub
            .with_history(self.last_sequence, |history| {
                for (sequence, event) in history.events {
                    self.last_sequence = *sequence;
                    if self.is_history_target(event) {
                        if let Some(event) = self.event_from_history(event) {
                            return Some(event);
                        }
                    }
                }
                None
            })
            .flatten();
        if event.is_some() {
            return Ok(event);
        }

        if !sample_due {
            return Ok(None);
        }
        // A one-shot wait must still detect a vanished pane and take a final sample at its deadline.
        self.poll_snapshot(api_tx, event_hub, false)
    }

    fn is_history_target(&self, event: &EventEnvelope) -> bool {
        event.event == EventKind::PaneAgentStatusChanged
            && matches!(&event.data, EventData::PaneAgentStatusChanged { pane_id, .. }
                if pane_id == &self.pane_id)
    }

    fn event_from_history(&mut self, event: &EventEnvelope) -> Option<SubscriptionEventEnvelope> {
        let EventData::PaneAgentStatusChanged {
            pane_id,
            workspace_id,
            agent_status,
            agent,
            title,
            display_agent,
            state_labels,
        } = &event.data
        else {
            return None;
        };
        self.last_status = Some(*agent_status);
        self.last_presentation = Some(PanePresentationSnapshot::from_event(
            title,
            display_agent,
            state_labels,
        ));
        self.initial_event = None;
        if self
            .status_filter
            .is_some_and(|wanted| wanted != *agent_status)
        {
            return None;
        }

        Some(SubscriptionEventEnvelope {
            event: SubscriptionEventKind::PaneAgentStatusChanged,
            data: SubscriptionEventData::PaneAgentStatusChanged(PaneAgentStatusChangedEvent {
                pane_id: pane_id.clone(),
                workspace_id: workspace_id.clone(),
                agent_status: *agent_status,
                agent: agent.clone(),
                title: title.clone(),
                display_agent: display_agent.clone(),
                state_labels: state_labels.clone(),
            }),
        })
    }

    fn poll_snapshot(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
        revision_gated: bool,
    ) -> Result<Option<SubscriptionEventEnvelope>, ErrorResponse> {
        if event_hub.current_sequence() != self.last_sequence {
            return Ok(None);
        } else if let Some(event) = self.initial_event.take() {
            return Ok(Some(SubscriptionEventEnvelope {
                event: SubscriptionEventKind::PaneAgentStatusChanged,
                data: SubscriptionEventData::PaneAgentStatusChanged(event),
            }));
        }

        let revision = event_hub.pane_status_revision();
        // Reconcile time-dependent presentation even if no change was published.
        if revision_gated && !self.sampled.needs_sample(revision, true) {
            return Ok(None);
        }

        let before_snapshot_sequence = self.last_sequence;
        let pane = pane_get(
            format!("{}:pane", self.request_prefix),
            &self.pane_id,
            api_tx,
        );
        let after_snapshot_sequence = event_hub.current_sequence();
        if after_snapshot_sequence != before_snapshot_sequence {
            return Ok(None);
        }
        self.sampled = SnapshotRevision::new(revision);
        let pane = pane?;

        let event = self.event_from_snapshot(pane);
        if event.is_some() {
            self.last_sequence = after_snapshot_sequence;
        }
        Ok(event)
    }

    fn event_from_snapshot(
        &mut self,
        pane: crate::api::schema::PaneInfo,
    ) -> Option<SubscriptionEventEnvelope> {
        let current_status = pane.agent_status;
        let current_presentation = PanePresentationSnapshot::from(&pane);
        let previous_status = self.last_status.replace(current_status);
        let previous_presentation = self.last_presentation.replace(current_presentation.clone());
        let presentation_changed = previous_presentation
            .as_ref()
            .is_some_and(|previous| previous != &current_presentation);
        let status_changed = previous_status.is_some_and(|previous| previous != current_status);
        if !(status_changed || presentation_changed) {
            return None;
        }
        if self
            .status_filter
            .is_some_and(|wanted| wanted != current_status)
        {
            return None;
        }

        Some(SubscriptionEventEnvelope {
            event: SubscriptionEventKind::PaneAgentStatusChanged,
            data: SubscriptionEventData::PaneAgentStatusChanged(PaneAgentStatusChangedEvent {
                pane_id: pane.pane_id,
                workspace_id: pane.workspace_id,
                agent_status: current_status,
                agent: pane.agent,
                title: pane.title,
                display_agent: pane.display_agent,
                state_labels: pane.state_labels,
            }),
        })
    }
}

impl ActiveScrollChangedSubscription {
    fn poll(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
    ) -> Option<SubscriptionEventEnvelope> {
        let revision = event_hub.pane_layout_revision();
        // A pane awaiting a runtime has no output watch to notify us yet.
        let pending = self.output.change_pending();
        if pending != Some(true)
            && !self.retry_read
            && !self.sampled.needs_sample(revision, pending.is_none())
        {
            return None;
        }

        let pane = scroll_watch(
            format!("{}:pane", self.request_prefix),
            &self.pane_id,
            api_tx,
            &self.output,
        );
        self.sampled = SnapshotRevision::new(revision);
        self.retry_read = false;
        match pane {
            Ok(pane) => self.event_from_snapshot(pane),
            Err(response) => {
                if response.error.code == "pane_not_found" {
                    self.output.disarm();
                } else {
                    // A response can be lost after the app already rearmed the watch.
                    self.retry_read = true;
                }
                None
            }
        }
    }

    fn event_from_snapshot(
        &mut self,
        pane: crate::api::schema::PaneInfo,
    ) -> Option<SubscriptionEventEnvelope> {
        let scroll = pane.scroll;
        if self.last_scroll == scroll {
            return None;
        }
        self.last_scroll = scroll;
        let scroll = scroll?;

        Some(SubscriptionEventEnvelope {
            event: SubscriptionEventKind::ScrollChanged,
            data: SubscriptionEventData::ScrollChanged(PaneScrollChangedEvent {
                pane_id: pane.pane_id,
                workspace_id: pane.workspace_id,
                scroll,
            }),
        })
    }
}

fn pane_get(
    request_id: String,
    pane_id: &str,
    api_tx: &ApiRequestSender,
) -> Result<crate::api::schema::PaneInfo, ErrorResponse> {
    pane_snapshot(
        request_id,
        Method::PaneGet(crate::api::schema::PaneTarget {
            pane_id: pane_id.to_owned(),
        }),
        api_tx,
    )
}

fn scroll_watch(
    request_id: String,
    pane_id: &str,
    api_tx: &ApiRequestSender,
    output: &OutputWaitSlot,
) -> Result<crate::api::schema::PaneInfo, ErrorResponse> {
    pane_snapshot(
        request_id,
        Method::PaneRead(PaneReadParams {
            pane_id: pane_id.to_owned(),
            source: crate::api::schema::ReadSource::Visible,
            lines: None,
            format: crate::api::schema::ReadFormat::Text,
            strip_ansi: true,
            intent: ReadIntent::ScrollWatch(output.clone()),
        }),
        api_tx,
    )
}

fn pane_snapshot(
    request_id: String,
    method: Method,
    api_tx: &ApiRequestSender,
) -> Result<crate::api::schema::PaneInfo, ErrorResponse> {
    let response = dispatch_to_app_with_timeout(
        Request {
            id: request_id.clone(),
            method,
        },
        api_tx,
        Some(APP_RESPONSE_TIMEOUT),
    );
    let value: serde_json::Value = serde_json::from_str(&response).map_err(|_| ErrorResponse {
        id: request_id.clone(),
        error: ErrorBody {
            code: "internal_error".into(),
            message: "failed to decode pane get response".into(),
        },
    })?;
    if value.get("error").is_some() {
        let response =
            serde_json::from_value::<ErrorResponse>(value).map_err(|_| ErrorResponse {
                id: request_id,
                error: ErrorBody {
                    code: "internal_error".into(),
                    message: "failed to decode pane get error".into(),
                },
            })?;
        return Err(response);
    }
    serde_json::from_value(value["result"]["pane"].clone()).map_err(|_| ErrorResponse {
        id: request_id,
        error: ErrorBody {
            code: "internal_error".into(),
            message: "failed to decode pane get result".into(),
        },
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use super::*;
    use crate::api::schema::{
        AgentStatus, EventData, EventEnvelope, EventKind, OutputMatch, PaneInfo, PaneReadResult,
        ReadIntent, ReadSource, ResponseResult, SuccessResponse,
    };
    use crate::api::ApiRequestMessage;
    use crate::pane::{PaneRuntime, TestOutputWatch};

    fn presentation_event(title: Option<&str>) -> EventEnvelope {
        EventEnvelope {
            event: EventKind::PaneAgentStatusChanged,
            data: EventData::PaneAgentStatusChanged {
                pane_id: "pane_1".into(),
                workspace_id: "workspace_1".into(),
                agent_status: AgentStatus::Working,
                agent: Some("pi".into()),
                title: title.map(str::to_string),
                display_agent: None,
                state_labels: HashMap::new(),
            },
        }
    }

    fn workspace_focused_event(workspace_id: &str) -> EventEnvelope {
        EventEnvelope {
            event: EventKind::WorkspaceFocused,
            data: EventData::WorkspaceFocused {
                workspace_id: workspace_id.into(),
            },
        }
    }

    fn pane_info_with_scroll(scroll: Option<PaneScrollInfo>) -> PaneInfo {
        PaneInfo {
            pane_id: "pane_1".into(),
            terminal_id: "terminal_1".into(),
            workspace_id: "workspace_1".into(),
            tab_id: "tab_1".into(),
            focused: true,
            cwd: None,
            foreground_cwd: None,
            restore_error: None,
            label: None,
            agent: None,
            title: None,
            terminal_title: None,
            terminal_title_stripped: None,
            display_agent: None,
            agent_status: AgentStatus::Unknown,
            state_labels: HashMap::new(),
            tokens: HashMap::new(),
            agent_session: None,
            scroll,
            revision: 0,
        }
    }

    #[test]
    fn output_subscription_samples_only_after_a_pane_change() {
        type Change = Box<dyn FnOnce(&mut Option<PaneRuntime>, &mut &'static str) + Send>;

        let (api_tx, mut api_rx) = tokio::sync::mpsc::unbounded_channel::<ApiRequestMessage>();
        let (change_tx, mut change_rx) =
            tokio::sync::mpsc::unbounded_channel::<(Change, std::sync::mpsc::Sender<()>)>();
        let reads = Arc::new(AtomicUsize::new(0));
        let app_reads = Arc::clone(&reads);
        let app = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let mut pane = Some(PaneRuntime::test_with_scrollback_bytes(
                        20,
                        4,
                        100_000,
                        b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nneedle\r\nseven",
                    ));
                    let mut tab_id = "tab_1";
                    loop {
                        tokio::select! {
                            Some((change, done)) = change_rx.recv() => {
                                change(&mut pane, &mut tab_id);
                                done.send(()).unwrap();
                            }
                            Some(message) = api_rx.recv() => {
                                let Method::PaneRead(params) = message.request.method else {
                                    panic!("expected pane read");
                                };
                                let ReadIntent::Watch(slot, reply) = params.intent else {
                                    panic!("expected a watched read");
                                };
                                let response = if let Some(pane) = &pane {
                                    pane.arm_output_wait(&slot);
                                    reply.complete_test(PaneReadResult {
                                        pane_id: params.pane_id,
                                        workspace_id: "workspace_1".into(),
                                        tab_id: tab_id.into(),
                                        source: params.source,
                                        format: params.format,
                                        text: pane.visible_text(),
                                        revision: 0,
                                        truncated: false,
                                    })
                                } else {
                                    reply.complete(Err(ErrorBody {
                                        code: "pane_not_found".into(),
                                        message: "pane_1 not found".into(),
                                    }))
                                };
                                app_reads.fetch_add(1, Ordering::Relaxed);
                                message.respond_to.send(response).unwrap();
                            }
                            else => break,
                        }
                    }
                });
        });

        let event_hub = EventHub::default();
        let subscribe = || {
            ActiveSubscription::new(
                Subscription::PaneOutputMatched {
                    pane_id: "pane_1".into(),
                    source: ReadSource::Visible,
                    lines: None,
                    r#match: OutputMatch::Substring {
                        value: "needle".into(),
                    },
                    strip_ansi: true,
                },
                "test",
                0,
                &api_tx,
                &event_hub,
                event_hub.current_sequence(),
                None,
            )
        };
        let mut subscription = subscribe().unwrap();
        let poll = |subscription: &mut ActiveSubscription, sample_due| {
            subscription
                .poll_batch(&api_tx, &event_hub, sample_due)
                .unwrap()
        };
        assert!(poll(&mut subscription, false).is_empty());
        let initial = poll(&mut subscription, true);
        assert_eq!(initial[0]["data"]["matched_line"], "needle");
        for _ in 0..4 {
            assert!(poll(&mut subscription, true).is_empty());
        }
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        let change_and_sample = |subscription: &mut ActiveSubscription, change: Change| {
            let before = reads.load(Ordering::Relaxed);
            let (done, changed) = std::sync::mpsc::channel();
            assert!(change_tx.send((change, done)).is_ok());
            changed.recv().unwrap();
            assert!(poll(subscription, false).is_empty());
            assert_eq!(reads.load(Ordering::Relaxed), before);
            let events = poll(subscription, true);
            assert_eq!(reads.load(Ordering::Relaxed), before + 1);
            events
        };
        let unmatched = change_and_sample(
            &mut subscription,
            Box::new(|pane, _| pane.as_ref().unwrap().scroll_up(2)),
        );
        assert!(unmatched.is_empty());
        let matched = change_and_sample(
            &mut subscription,
            Box::new(|pane, tab_id| {
                *tab_id = "tab_2";
                pane.as_ref().unwrap().scroll_down(2);
            }),
        );
        assert_eq!(matched[0]["data"]["read"]["tab_id"], "tab_2");
        assert_eq!(matched[0]["data"]["matched_line"], "needle");

        let offset = change_and_sample(
            &mut subscription,
            Box::new(|pane, _| pane.as_ref().unwrap().set_scroll_offset_from_bottom(2)),
        );
        assert!(offset.is_empty());
        let reset = change_and_sample(
            &mut subscription,
            Box::new(|pane, _| pane.as_ref().unwrap().scroll_reset()),
        );
        assert_eq!(reset[0]["data"]["matched_line"], "needle");
        let resized = change_and_sample(
            &mut subscription,
            Box::new(|pane, _| pane.as_ref().unwrap().resize(5, 24, 0, 0)),
        );
        assert!(resized.is_empty());
        let cleared = change_and_sample(
            &mut subscription,
            Box::new(|pane, _| pane.as_ref().unwrap().clear_screen().unwrap()),
        );
        assert!(cleared.is_empty());

        let replaced = change_and_sample(
            &mut subscription,
            Box::new(|pane, _| {
                *pane = Some(PaneRuntime::test_with_screen_bytes(24, 5, b"new needle"));
            }),
        );
        assert_eq!(replaced[0]["data"]["matched_line"], "new needle");
        assert!(change_and_sample(&mut subscription, Box::new(|pane, _| *pane = None)).is_empty());
        let after_close = reads.load(Ordering::Relaxed);
        assert!(poll(&mut subscription, true).is_empty());
        assert_eq!(reads.load(Ordering::Relaxed), after_close);
        assert_eq!(subscribe().err().unwrap().error.code, "pane_not_found");

        drop(api_tx);
        drop(change_tx);
        app.join().unwrap();
    }

    #[test]
    fn output_subscription_retries_a_failed_read_without_another_change() {
        for malformed_response in [None, Some(r#"{"result":{"read":null}}"#)] {
            let (api_tx, mut api_rx) = tokio::sync::mpsc::unbounded_channel::<ApiRequestMessage>();
            let watch = Arc::new(TestOutputWatch::default());
            let app_watch = Arc::clone(&watch);
            let app = std::thread::spawn(move || {
                for text in [Some("quiet"), None, Some("needle")] {
                    let message = api_rx.blocking_recv().unwrap();
                    let Method::PaneRead(params) = message.request.method else {
                        panic!("expected pane read");
                    };
                    let ReadIntent::Watch(slot, reply) = params.intent else {
                        panic!("expected a watched read");
                    };
                    app_watch.arm(&slot);
                    let response = if let Some(text) = text {
                        reply.complete_test(PaneReadResult {
                            pane_id: params.pane_id,
                            workspace_id: "workspace_1".into(),
                            tab_id: "tab_1".into(),
                            source: params.source,
                            format: params.format,
                            text: text.into(),
                            revision: 0,
                            truncated: false,
                        })
                    } else if let Some(response) = malformed_response {
                        response.to_owned()
                    } else {
                        // Drop the response channel after arming, as when dispatch loses the response.
                        continue;
                    };
                    message.respond_to.send(response).unwrap();
                }
            });

            let event_hub = EventHub::default();
            let mut subscription = ActiveSubscription::new(
                Subscription::PaneOutputMatched {
                    pane_id: "pane_1".into(),
                    source: ReadSource::Visible,
                    lines: None,
                    r#match: OutputMatch::Substring {
                        value: "needle".into(),
                    },
                    strip_ansi: true,
                },
                "retry",
                0,
                &api_tx,
                &event_hub,
                event_hub.current_sequence(),
                None,
            )
            .unwrap();
            let mut poll = |due| subscription.poll_batch(&api_tx, &event_hub, due).unwrap();
            assert!(poll(true).is_empty());
            watch.notify();
            assert!(poll(true).is_empty());
            assert!(poll(false).is_empty());
            let events = poll(true);
            assert_eq!(events[0]["data"]["matched_line"], "needle");
            assert!(poll(true).is_empty());

            app.join().unwrap();
        }
    }

    #[test]
    fn lifecycle_subscription_skips_history_but_keeps_setup_window_events() {
        let event_hub = EventHub::default();
        event_hub.push(workspace_focused_event("before_subscription"));
        let event_start_sequence = event_hub.current_sequence();
        event_hub.push(workspace_focused_event("during_setup"));

        let (api_tx, _api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut subscription = ActiveSubscription::new(
            Subscription::WorkspaceFocused {},
            "test",
            0,
            &api_tx,
            &event_hub,
            event_start_sequence,
            None,
        )
        .expect("workspace focus subscription");

        let setup_event = subscription
            .poll(&api_tx, &event_hub)
            .expect("setup-window event");
        assert_eq!(setup_event["data"]["workspace_id"], "during_setup");
        assert!(subscription.poll(&api_tx, &event_hub).is_none());

        event_hub.push(workspace_focused_event("after_setup"));
        let live_event = subscription.poll(&api_tx, &event_hub).expect("live event");
        assert_eq!(live_event["data"]["workspace_id"], "after_setup");
    }

    #[test]
    fn workspace_metadata_subscription_uses_dedicated_event_kind() {
        let event_hub = EventHub::default();
        let (api_tx, _api_rx) = tokio::sync::mpsc::unbounded_channel();
        let subscription = ActiveSubscription::new(
            Subscription::WorkspaceMetadataUpdated {},
            "test",
            0,
            &api_tx,
            &event_hub,
            event_hub.current_sequence(),
            None,
        )
        .expect("workspace metadata subscription");

        assert!(matches!(
            subscription,
            ActiveSubscription::Event(ActiveEventSubscription {
                event_kind: EventKind::WorkspaceMetadataUpdated,
                ..
            })
        ));
    }

    #[test]
    fn lifecycle_batch_drains_in_order_and_advances_past_unmatched_events() {
        let event_hub = EventHub::default();
        event_hub.push(workspace_focused_event("old"));
        let start = event_hub.current_sequence();
        event_hub.push(workspace_focused_event("setup"));
        let (api_tx, _api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut subscription = ActiveSubscription::new(
            Subscription::WorkspaceFocused {},
            "batch",
            0,
            &api_tx,
            &event_hub,
            start,
            None,
        )
        .unwrap();
        event_hub.push(presentation_event(None));
        event_hub.push(workspace_focused_event("live"));
        let events = subscription.poll_batch(&api_tx, &event_hub, true).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["data"]["workspace_id"], "setup");
        assert_eq!(events[1]["data"]["workspace_id"], "live");
        assert!(subscription
            .poll_batch(&api_tx, &event_hub, true)
            .unwrap()
            .is_empty());
        let ActiveSubscription::Event(subscription) = subscription else {
            panic!("expected lifecycle subscription");
        };
        assert_eq!(subscription.last_sequence, event_hub.current_sequence());
    }

    #[test]
    fn connection_batch_matches_individual_filters_with_distinct_start_cursors() {
        let hub = EventHub::default();
        let (api_tx, _api_rx) = tokio::sync::mpsc::unbounded_channel();
        let start = hub.current_sequence();
        hub.push(workspace_focused_event("setup"));
        let later = hub.current_sequence();
        let event_filter = |last_sequence| {
            ActiveSubscription::Event(ActiveEventSubscription {
                event_kind: EventKind::WorkspaceFocused,
                last_sequence,
            })
        };
        let status_filter = || {
            ActiveSubscription::AgentStatusChanged(Box::new(ActiveAgentStatusChangedSubscription {
                pane_id: "pane_1".into(),
                status_filter: None,
                last_status: None,
                last_presentation: None,
                last_sequence: later,
                initial_event: None,
                sampled: SnapshotRevision::new(0),
                request_prefix: "test".into(),
            }))
        };
        let mut unrelated = presentation_event(Some("not for this pane"));
        if let EventData::PaneAgentStatusChanged { pane_id, .. } = &mut unrelated.data {
            *pane_id = "pane_2".into();
        }
        hub.push(unrelated);
        hub.push(presentation_event(Some("momentary")));
        hub.push(workspace_focused_event("live"));
        hub.push(presentation_event(None));
        let make_filters = || [event_filter(start), status_filter(), event_filter(later)];
        let mut subscriptions = make_filters();
        let mut batch = SubscriptionBatch::new(&subscriptions);
        batch.collect(&subscriptions, &hub);
        let results: Vec<_> = subscriptions
            .iter_mut()
            .enumerate()
            .map(|(index, filter)| batch.poll(index, filter, &api_tx, &hub, false).unwrap())
            .collect();
        let individual: Vec<_> = make_filters()
            .into_iter()
            .map(|mut filter| filter.poll_batch(&api_tx, &hub, false).unwrap())
            .collect();
        assert_eq!(results, individual);
        assert_eq!(results[0][0]["data"]["workspace_id"], "setup");
        assert_eq!(results[0][1]["data"]["workspace_id"], "live");
        assert_eq!(results[1].len(), 2);
        assert_eq!(results[1][0]["data"]["title"], "momentary");
        assert!(results[1][1]["data"]["title"].is_null());
        assert_eq!(results[2].len(), 1);
        assert_eq!(results[2][0]["data"]["workspace_id"], "live");
    }

    #[test]
    fn agent_status_batch_catches_up_between_collection_and_sampling() {
        for matching_mid_pass in [false, true] {
            let hub = EventHub::default();
            let mut subscriptions = [ActiveSubscription::AgentStatusChanged(Box::new(
                ActiveAgentStatusChangedSubscription {
                    pane_id: "pane_1".into(),
                    status_filter: Some(AgentStatus::Working),
                    last_status: Some(AgentStatus::Working),
                    last_presentation: None,
                    last_sequence: hub.current_sequence(),
                    initial_event: Some(PaneAgentStatusChangedEvent {
                        pane_id: "pane_1".into(),
                        workspace_id: "workspace_1".into(),
                        agent_status: AgentStatus::Working,
                        agent: Some("pi".into()),
                        title: Some("initial".into()),
                        display_agent: None,
                        state_labels: HashMap::new(),
                    }),
                    sampled: SnapshotRevision::new(hub.pane_status_revision()),
                    request_prefix: "batch".into(),
                },
            ))];
            let (api_tx, _api_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut batch = SubscriptionBatch::new(&subscriptions);
            batch.collect(&subscriptions, &hub);
            // Simulate an event published by an earlier subscription's app request.
            hub.push(workspace_focused_event("during pass"));
            if matching_mid_pass {
                hub.push(presentation_event(Some("transition")));
            }
            let events = batch
                .poll(0, &mut subscriptions[0], &api_tx, &hub, true)
                .unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0]["data"]["title"],
                if matching_mid_pass {
                    "transition"
                } else {
                    "initial"
                }
            );

            batch.collect(&subscriptions, &hub);
            assert!(batch
                .poll(0, &mut subscriptions[0], &api_tx, &hub, false)
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn agent_status_batch_preserves_transitions_filters_and_initial_state_ordering() {
        for filtered in [false, true] {
            let event_hub = EventHub::default();
            let mut subscription = ActiveSubscription::AgentStatusChanged(Box::new(
                ActiveAgentStatusChangedSubscription {
                    pane_id: "pane_1".into(),
                    status_filter: filtered.then_some(AgentStatus::Working),
                    last_status: Some(AgentStatus::Working),
                    last_presentation: None,
                    last_sequence: event_hub.current_sequence(),
                    initial_event: Some(PaneAgentStatusChangedEvent {
                        pane_id: "pane_1".into(),
                        workspace_id: "workspace_1".into(),
                        agent_status: AgentStatus::Working,
                        agent: Some("pi".into()),
                        title: Some("stale initial snapshot".into()),
                        display_agent: None,
                        state_labels: HashMap::new(),
                    }),
                    sampled: SnapshotRevision::new(event_hub.pane_status_revision()),
                    request_prefix: "batch".into(),
                },
            ));
            for (status, title) in [
                (AgentStatus::Working, "started"),
                (AgentStatus::Blocked, "approval"),
                (AgentStatus::Idle, "finished"),
                (AgentStatus::Working, "restarted"),
            ] {
                let mut event = presentation_event(Some(title));
                let EventData::PaneAgentStatusChanged { agent_status, .. } = &mut event.data else {
                    panic!("expected status data");
                };
                *agent_status = status;
                event_hub.push(event);
            }
            let (api_tx, _api_rx) = tokio::sync::mpsc::unbounded_channel();
            let events = subscription.poll_batch(&api_tx, &event_hub, true).unwrap();
            let titles = events
                .iter()
                .map(|event| event["data"]["title"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                titles,
                if filtered {
                    vec!["started", "restarted"]
                } else {
                    vec!["started", "approval", "finished", "restarted"]
                }
            );
            let ActiveSubscription::AgentStatusChanged(subscription) = subscription else {
                panic!("expected agent subscription");
            };
            assert_eq!(subscription.last_sequence, event_hub.current_sequence());
            assert!(subscription.initial_event.is_none());
        }
    }

    #[test]
    fn scroll_subscription_skips_idle_app_reads_and_coalesces_changes() {
        let (api_tx, mut api_rx) = tokio::sync::mpsc::unbounded_channel::<ApiRequestMessage>();
        let watch = Arc::new(TestOutputWatch::default());
        let app_watch = Arc::clone(&watch);
        let reads = Arc::new(AtomicUsize::new(0));
        let app_reads = Arc::clone(&reads);
        let app = std::thread::spawn(move || {
            while let Some(message) = api_rx.blocking_recv() {
                let Method::PaneRead(params) = message.request.method else {
                    panic!("expected watched pane snapshot");
                };
                let ReadIntent::ScrollWatch(slot) = params.intent else {
                    panic!("expected scroll watch");
                };
                app_watch.arm(&slot);
                let sample = app_reads.fetch_add(1, Ordering::Relaxed);
                let pane = pane_info_with_scroll(Some(PaneScrollInfo {
                    offset_from_bottom: sample as u64 * 8,
                    max_offset_from_bottom: 40,
                    viewport_rows: 20,
                }));
                if sample == 1 {
                    // A viewport change after capture but before reply still needs sampling.
                    app_watch.notify();
                }
                message
                    .respond_to
                    .send(
                        serde_json::to_string(&SuccessResponse {
                            id: message.request.id,
                            result: ResponseResult::PaneInfo { pane },
                        })
                        .unwrap(),
                    )
                    .unwrap();
            }
        });

        let hub = EventHub::default();
        let mut subscription = ActiveSubscription::new(
            Subscription::PaneScrollChanged {
                pane_id: "pane_1".into(),
            },
            "scroll",
            0,
            &api_tx,
            &hub,
            hub.current_sequence(),
            None,
        )
        .unwrap();
        let poll = |subscription: &mut ActiveSubscription, sample_due| {
            subscription.poll_batch(&api_tx, &hub, sample_due).unwrap()
        };
        for _ in 0..4 {
            assert!(poll(&mut subscription, true).is_empty());
        }
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        watch.notify();
        watch.notify();
        assert!(poll(&mut subscription, false).is_empty());
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        let scroll = poll(&mut subscription, true);
        assert_eq!(scroll[0]["data"]["scroll"]["offset_from_bottom"], 8);
        assert_eq!(reads.load(Ordering::Relaxed), 2);

        let scroll = poll(&mut subscription, true);
        assert_eq!(scroll[0]["data"]["scroll"]["offset_from_bottom"], 16);
        assert!(poll(&mut subscription, true).is_empty());
        assert_eq!(reads.load(Ordering::Relaxed), 3);
        drop(api_tx);
        app.join().unwrap();
    }

    #[test]
    fn agent_subscription_samples_after_unpublished_state_revision() {
        let (api_tx, mut api_rx) = tokio::sync::mpsc::unbounded_channel::<ApiRequestMessage>();
        let reads = Arc::new(AtomicUsize::new(0));
        let app_reads = Arc::clone(&reads);
        let app = std::thread::spawn(move || {
            while let Some(message) = api_rx.blocking_recv() {
                assert!(matches!(message.request.method, Method::PaneGet(_)));
                let mut pane = pane_info_with_scroll(None);
                let sample = app_reads.fetch_add(1, Ordering::Relaxed);
                pane.agent_status = if sample == 0 {
                    AgentStatus::Done
                } else {
                    AgentStatus::Idle
                };
                message
                    .respond_to
                    .send(
                        serde_json::to_string(&SuccessResponse {
                            id: message.request.id,
                            result: ResponseResult::PaneInfo { pane },
                        })
                        .unwrap(),
                    )
                    .unwrap();
            }
        });

        let hub = EventHub::default();
        let mut subscription = ActiveSubscription::new(
            Subscription::PaneAgentStatusChanged {
                pane_id: "pane_1".into(),
                agent_status: None,
            },
            "agent",
            0,
            &api_tx,
            &hub,
            hub.current_sequence(),
            None,
        )
        .unwrap();
        let poll = |subscription: &mut ActiveSubscription| {
            subscription.poll_batch(&api_tx, &hub, true).unwrap()
        };
        assert!(poll(&mut subscription).is_empty());
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        hub.pane_status_revision_handle()
            .fetch_add(1, Ordering::Release);
        let event = poll(&mut subscription);
        assert_eq!(event[0]["data"]["agent_status"], "idle");
        assert!(poll(&mut subscription).is_empty());
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        drop(api_tx);
        app.join().unwrap();
    }

    #[test]
    fn scroll_subscription_emits_when_scroll_snapshot_changes() {
        let at_bottom = PaneScrollInfo {
            offset_from_bottom: 0,
            max_offset_from_bottom: 40,
            viewport_rows: 20,
        };
        let scrolled_back = PaneScrollInfo {
            offset_from_bottom: 8,
            max_offset_from_bottom: 40,
            viewport_rows: 20,
        };
        let mut subscription = ActiveScrollChangedSubscription {
            pane_id: "pane_1".into(),
            last_scroll: Some(at_bottom),
            output: OutputWaitSlot::default(),
            sampled: SnapshotRevision::new(0),
            retry_read: false,
            request_prefix: "test".into(),
        };

        assert!(subscription
            .event_from_snapshot(pane_info_with_scroll(Some(at_bottom)))
            .is_none());

        let event = subscription
            .event_from_snapshot(pane_info_with_scroll(Some(scrolled_back)))
            .expect("scroll event");
        assert_eq!(event.event, SubscriptionEventKind::ScrollChanged);
        let SubscriptionEventData::ScrollChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert_eq!(data.pane_id, "pane_1");
        assert_eq!(data.workspace_id, "workspace_1");
        assert_eq!(data.scroll, scrolled_back);
    }

    #[test]
    fn agent_status_subscription_replays_queued_metadata_set_and_expiry_events() {
        let event_hub = EventHub::default();
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: None,
            last_status: Some(AgentStatus::Working),
            last_presentation: Some(PanePresentationSnapshot {
                title: None,
                display_agent: None,
                state_labels: HashMap::new(),
            }),
            last_sequence: event_hub.current_sequence(),
            initial_event: None,
            sampled: SnapshotRevision::new(event_hub.pane_status_revision()),
            request_prefix: "test".into(),
        };

        event_hub.push(presentation_event(Some("short lived")));
        event_hub.push(presentation_event(None));

        let set_event = subscription
            .poll(&tokio::sync::mpsc::unbounded_channel().0, &event_hub)
            .expect("set event");
        let SubscriptionEventData::PaneAgentStatusChanged(set_data) = set_event.data else {
            panic!("wrong event data");
        };
        assert_eq!(set_data.title.as_deref(), Some("short lived"));

        let expiry_event = subscription
            .poll(&tokio::sync::mpsc::unbounded_channel().0, &event_hub)
            .expect("expiry event");
        let SubscriptionEventData::PaneAgentStatusChanged(expiry_data) = expiry_event.data else {
            panic!("wrong event data");
        };
        assert_eq!(expiry_data.title, None);
    }

    #[test]
    fn agent_status_subscription_prefers_setup_window_events_over_initial_snapshot() {
        let event_hub = EventHub::default();
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: Some(AgentStatus::Working),
            last_status: Some(AgentStatus::Working),
            last_presentation: Some(PanePresentationSnapshot {
                title: None,
                display_agent: None,
                state_labels: HashMap::new(),
            }),
            last_sequence: event_hub.current_sequence(),
            initial_event: Some(PaneAgentStatusChangedEvent {
                pane_id: "pane_1".into(),
                workspace_id: "workspace_1".into(),
                agent_status: AgentStatus::Working,
                agent: Some("pi".into()),
                title: None,
                display_agent: None,
                state_labels: HashMap::new(),
            }),
            sampled: SnapshotRevision::new(event_hub.pane_status_revision()),
            request_prefix: "test".into(),
        };

        event_hub.push(presentation_event(Some("short lived")));
        event_hub.push(presentation_event(None));

        let set_event = subscription
            .poll(&tokio::sync::mpsc::unbounded_channel().0, &event_hub)
            .expect("set event");
        let SubscriptionEventData::PaneAgentStatusChanged(set_data) = set_event.data else {
            panic!("wrong event data");
        };
        assert_eq!(set_data.title.as_deref(), Some("short lived"));

        let expiry_event = subscription
            .poll(&tokio::sync::mpsc::unbounded_channel().0, &event_hub)
            .expect("expiry event");
        let SubscriptionEventData::PaneAgentStatusChanged(expiry_data) = expiry_event.data else {
            panic!("wrong event data");
        };
        assert_eq!(expiry_data.title, None);
    }

    #[test]
    fn agent_status_subscription_emits_setup_window_event_already_reflected_by_probe() {
        let event_hub = EventHub::default();
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: Some(AgentStatus::Working),
            last_status: Some(AgentStatus::Working),
            last_presentation: Some(PanePresentationSnapshot {
                title: Some("short lived".into()),
                display_agent: None,
                state_labels: HashMap::new(),
            }),
            last_sequence: event_hub.current_sequence(),
            initial_event: Some(PaneAgentStatusChangedEvent {
                pane_id: "pane_1".into(),
                workspace_id: "workspace_1".into(),
                agent_status: AgentStatus::Working,
                agent: Some("pi".into()),
                title: Some("short lived".into()),
                display_agent: None,
                state_labels: HashMap::new(),
            }),
            sampled: SnapshotRevision::new(event_hub.pane_status_revision()),
            request_prefix: "test".into(),
        };

        event_hub.push(presentation_event(Some("short lived")));

        let event = subscription
            .poll(&tokio::sync::mpsc::unbounded_channel().0, &event_hub)
            .expect("setup-window event");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert_eq!(data.title.as_deref(), Some("short lived"));
        assert!(subscription.initial_event.is_none());
    }
}
