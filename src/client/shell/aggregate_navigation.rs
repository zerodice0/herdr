//! Endpoint-qualified rows shared by aggregate navigation surfaces.

use super::*;
use crate::protocol::ClientShellAgent;
use std::ops::Range;

#[derive(Clone, Copy)]
pub(super) struct CachedEndpointSnapshot<'a> {
    pub(super) endpoint_index: usize,
    pub(super) endpoint_id: &'a ClientEndpointId,
    pub(super) label: &'a str,
    pub(super) status: ClientEndpointStatus,
    pub(super) snapshot: &'a ClientShellSnapshot,
    pub(super) agent_recency: &'a HashMap<String, u64>,
    pub(super) agent_presentation: &'a super::endpoint_agent_state::EndpointAgentPresentation,
}

impl CachedEndpointSnapshot<'_> {
    pub(super) fn stale(self) -> bool {
        self.status != ClientEndpointStatus::Online
    }
}

pub(super) fn cached_endpoint_snapshots(
    endpoints: &[ClientShellEndpoint],
) -> impl Iterator<Item = CachedEndpointSnapshot<'_>> {
    endpoints
        .iter()
        .enumerate()
        .filter_map(|(endpoint_index, endpoint)| {
            endpoint
                .snapshot
                .as_deref()
                .map(|snapshot| CachedEndpointSnapshot {
                    endpoint_index,
                    endpoint_id: &endpoint.endpoint_id,
                    label: &endpoint.label,
                    status: endpoint.status,
                    snapshot,
                    agent_recency: &endpoint.agent_recency,
                    agent_presentation: &endpoint.agent_presentation,
                })
        })
}

pub(super) struct AggregateAgentRow<'a> {
    pub(super) endpoint: CachedEndpointSnapshot<'a>,
    pub(super) agent: &'a ClientShellAgent,
    pub(super) recency: u64,
}

pub(super) struct AggregateAgentTarget {
    pub(super) endpoint_id: ClientEndpointId,
    pub(super) pane_id: String,
}

pub(super) fn aggregate_agent_rows<'a>(
    endpoints: &'a [ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    sort: crate::config::AgentPanelSortConfig,
) -> Vec<AggregateAgentRow<'a>> {
    let active_index = endpoints
        .iter()
        .position(|endpoint| &endpoint.endpoint_id == active_endpoint_id);
    let active_view = active_index.and_then(|index| {
        let endpoint = &endpoints[index];
        if !endpoint.agent_view_projection_supported {
            return None;
        }
        match ClientShellState::endpoint_agent_view(endpoint) {
            Some(Ok(view)) => Some(Ok(view.as_ref())),
            Some(Err(())) => Some(Err(())),
            None if endpoint
                .snapshot
                .as_deref()
                .is_some_and(|snapshot| snapshot.agent_view_label.is_none()) =>
            {
                Some(Ok(None))
            }
            None => Some(Err(())),
        }
    });

    if let Some(Ok(view)) = active_view {
        let mut rows = cached_endpoint_snapshots(endpoints)
            .flat_map(|endpoint| {
                endpoint
                    .snapshot
                    .agents
                    .iter()
                    .map(move |agent| AggregateAgentRow {
                        recency: endpoint
                            .agent_recency
                            .get(&agent.pane_id)
                            .copied()
                            .unwrap_or_default(),
                        endpoint,
                        agent,
                    })
            })
            .collect::<Vec<_>>();
        if let Some(view) = view {
            let context = active_index
                .and_then(|index| endpoints[index].snapshot.as_deref())
                .map(|snapshot| crate::agent_view_eval::AgentViewContext {
                    scope: active_index.unwrap_or_default(),
                    workspace_id: snapshot.focused_workspace_id.clone(),
                    tab_id: snapshot.focused_tab_id.clone(),
                });
            if let (Some(context), Some(filter)) = (context.as_ref(), view.filter.as_ref()) {
                rows.retain(|row| {
                    crate::agent_view_eval::matches_filter(
                        context,
                        &ClientAgentViewEntry::new(row),
                        filter,
                    )
                });
            }
            if !view.sort.is_empty() {
                rows.sort_by(|left, right| {
                    crate::agent_view_eval::compare_entries(
                        &ClientAgentViewEntry::new(left),
                        &ClientAgentViewEntry::new(right),
                        &view.sort,
                    )
                });
                return rows;
            }
        }
        sort_aggregate_rows(&mut rows, sort);
        return rows;
    }

    let mut rows = cached_endpoint_snapshots(endpoints)
        .flat_map(|endpoint| {
            super::agent_sidebar::ordered_agents(endpoint.snapshot, sort)
                .into_iter()
                .map(move |agent| AggregateAgentRow {
                    recency: endpoint
                        .agent_recency
                        .get(&agent.pane_id)
                        .copied()
                        .unwrap_or_default(),
                    endpoint,
                    agent,
                })
        })
        .collect::<Vec<_>>();
    sort_aggregate_rows(&mut rows, sort);
    rows
}

fn sort_aggregate_rows(
    rows: &mut [AggregateAgentRow<'_>],
    sort: crate::config::AgentPanelSortConfig,
) {
    if sort == crate::config::AgentPanelSortConfig::Priority {
        rows.sort_by_key(|row| {
            (
                row.endpoint.stale(),
                std::cmp::Reverse(status_priority(row.agent.agent_status)),
                std::cmp::Reverse(row.recency),
            )
        });
    }
}

struct ClientAgentViewEntry<'a> {
    endpoint_index: usize,
    snapshot: &'a ClientShellSnapshot,
    agent: &'a ClientShellAgent,
    seen: bool,
}

impl<'a> ClientAgentViewEntry<'a> {
    fn new(row: &AggregateAgentRow<'a>) -> Self {
        Self {
            endpoint_index: row.endpoint.endpoint_index,
            snapshot: row.endpoint.snapshot,
            agent: row.agent,
            seen: row.endpoint.agent_presentation.seen(row.agent),
        }
    }
}

impl crate::agent_view_eval::AgentViewEntry for ClientAgentViewEntry<'_> {
    fn scope(&self) -> usize {
        self.endpoint_index
    }

    fn status(&self) -> &'static str {
        status_text(self.agent.agent_status)
    }

    fn workspace_id(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some(std::borrow::Cow::Borrowed(&self.agent.workspace_id))
    }

    fn tab_id(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some(std::borrow::Cow::Borrowed(&self.agent.tab_id))
    }

    fn pane_id(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some(std::borrow::Cow::Borrowed(&self.agent.pane_id))
    }

    fn agent(&self) -> Option<&str> {
        self.agent.agent.as_deref()
    }

    fn seen(&self) -> bool {
        self.seen
    }

    fn state_change_seq(&self) -> Option<u64> {
        Some(self.agent.state_change_seq)
    }

    fn token(&self, token: &str) -> Option<&str> {
        self.agent
            .tokens
            .iter()
            .find(|(name, _)| name == token)
            .map(|(_, value)| value.as_str())
    }

    fn workspace_order(&self) -> Option<u64> {
        self.snapshot
            .workspaces
            .iter()
            .position(|workspace| workspace.workspace_id == self.agent.workspace_id)
            .map(|index| index as u64)
    }

    fn tab_order(&self) -> Option<u64> {
        self.snapshot
            .tabs
            .iter()
            .find(|tab| tab.tab_id == self.agent.tab_id)
            .map(|tab| tab.number as u64)
    }

    fn pane_order(&self) -> Option<u64> {
        let suffix = self
            .agent
            .pane_id
            .strip_prefix(&self.agent.workspace_id)?
            .strip_prefix(":p")?;
        crate::workspace::decode_public_number(suffix).map(|number| number as u64)
    }

    fn attention(&self) -> u64 {
        u64::from(status_priority(self.agent.agent_status))
    }
}

pub(super) fn online_agent_targets(
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    sort: crate::config::AgentPanelSortConfig,
) -> Vec<AggregateAgentTarget> {
    aggregate_agent_rows(endpoints, active_endpoint_id, sort)
        .into_iter()
        .filter(|row| !row.endpoint.stale())
        .map(|row| AggregateAgentTarget {
            endpoint_id: row.endpoint.endpoint_id.clone(),
            pane_id: row.agent.pane_id.clone(),
        })
        .collect()
}

#[derive(Debug)]
struct NavigatorEndpointKey {
    id: ClientEndpointId,
    label: String,
    status: ClientEndpointStatus,
    snapshot_epoch: Option<u64>,
}

#[derive(Debug)]
struct NavigatorSourceKey {
    active_endpoint_id: ClientEndpointId,
    endpoints: Vec<NavigatorEndpointKey>,
}

impl NavigatorSourceKey {
    fn matches(&self, endpoints: &[ClientShellEndpoint], active: &ClientEndpointId) -> bool {
        // Endpoint order, IDs, labels, status, the active endpoint, and the
        // accepted snapshots (including locally projected agent status) are
        // the only source inputs. Sidebar collapse and config do not affect
        // Go to; selection, scroll, and search focus only affect presentation.
        self.active_endpoint_id == *active
            && self.endpoints.len() == endpoints.len()
            && self.endpoints.iter().zip(endpoints).all(|(key, endpoint)| {
                key.id == endpoint.endpoint_id
                    && key.label == endpoint.label
                    && key.status == endpoint.status
                    && key.snapshot_epoch == endpoint.navigator_snapshot_epoch()
            })
    }
}

#[derive(Debug)]
enum NavigatorSearchEntry {
    Machine {
        row: Option<usize>,
        label: Range<usize>,
    },
    Workspace {
        row: usize,
        label: Range<usize>,
        branch: Option<Range<usize>>,
    },
    Tab(Range<usize>),
    Pane {
        row: usize,
        fields: Range<usize>,
    },
}

#[derive(Debug, Default)]
struct NavigatorSource {
    rows: Vec<ClientNavigatorRow>,
    search: Vec<NavigatorSearchEntry>,
    fields: Vec<Range<usize>>,
    folded_text: String,
    target_order: Vec<usize>,
}

#[derive(Debug, Default)]
pub(super) struct NavigatorModel {
    key: Option<NavigatorSourceKey>,
    source: NavigatorSource,
    query: String,
    filter: Option<ClientNavigatorFilter>,
    visible: Vec<usize>,
    visible_positions: Vec<Option<usize>>,
    first_pane: Option<usize>,
    pub(super) terminal_count: usize,
    #[cfg(test)]
    pub(super) source_builds: usize,
    #[cfg(test)]
    pub(super) view_builds: usize,
}

impl NavigatorModel {
    pub(super) fn matches(
        &self,
        endpoints: &[ClientShellEndpoint],
        active: &ClientEndpointId,
        query: &str,
        filter: Option<ClientNavigatorFilter>,
    ) -> bool {
        self.query == query.trim()
            && self.filter == filter
            && self
                .key
                .as_ref()
                .is_some_and(|key| key.matches(endpoints, active))
    }

    pub(super) fn refresh(
        &mut self,
        endpoints: &[ClientShellEndpoint],
        active: &ClientEndpointId,
        query: &str,
        filter: Option<ClientNavigatorFilter>,
    ) {
        let query = query.trim();
        let source_changed = self
            .key
            .as_ref()
            .is_none_or(|key| !key.matches(endpoints, active));
        if !source_changed && self.query == query && self.filter == filter {
            return;
        }
        if source_changed {
            self.key = Some(NavigatorSourceKey {
                active_endpoint_id: active.clone(),
                endpoints: endpoints
                    .iter()
                    .map(|endpoint| NavigatorEndpointKey {
                        id: endpoint.endpoint_id.clone(),
                        label: endpoint.label.clone(),
                        status: endpoint.status,
                        snapshot_epoch: endpoint.navigator_snapshot_epoch(),
                    })
                    .collect(),
            });
            self.source = NavigatorSource::build(endpoints, active);
            self.visible.clear();
            self.visible_positions.clear();
            self.visible_positions.resize(self.source.rows.len(), None);
            #[cfg(test)]
            {
                self.source_builds += 1;
            }
        }
        self.query.clear();
        self.query.push_str(query);
        self.filter = filter;
        self.update_visible_rows();
        #[cfg(test)]
        {
            self.view_builds += 1;
        }
    }

    fn update_visible_rows(&mut self) {
        use crate::api::schema::AgentStatus;

        let query = self.query.to_lowercase();
        let words = query.split_whitespace().collect::<Vec<_>>();
        // Each field is folded once per source model. All words must occur
        // within one field, not be distributed across unrelated fields.
        let text = |range: &Range<usize>| {
            let field = &self.source.folded_text[range.clone()];
            words.iter().all(|word| field.contains(word))
        };
        let status = self.filter.map(|filter| match filter {
            ClientNavigatorFilter::Blocked => AgentStatus::Blocked,
            ClientNavigatorFilter::Working => AgentStatus::Working,
            ClientNavigatorFilter::Idle => AgentStatus::Idle,
            ClientNavigatorFilter::Done => AgentStatus::Done,
        });
        let show_all = status.is_none() && words.is_empty();

        for row in self.visible.drain(..) {
            self.visible_positions[row] = None;
        }
        self.first_pane = None;
        self.terminal_count = 0;
        let mut append = |row: usize| {
            self.visible_positions[row] = Some(self.visible.len());
            if self.source.rows[row].status.is_some() {
                self.first_pane.get_or_insert(self.visible.len());
                self.terminal_count += 1;
            }
            self.visible.push(row);
        };
        let mut endpoint_matches = false;
        let mut workspace_matches = false;
        let mut tab_matches = false;
        let mut pending_endpoint = None;
        let mut pending_workspace = None;
        for entry in &self.source.search {
            match entry {
                NavigatorSearchEntry::Machine { row, label } => {
                    endpoint_matches = !words.is_empty() && text(label);
                    pending_endpoint = *row;
                    if show_all || endpoint_matches {
                        pending_endpoint.take().into_iter().for_each(&mut append);
                    }
                }
                NavigatorSearchEntry::Workspace { row, label, branch } => {
                    workspace_matches =
                        endpoint_matches || text(label) || branch.as_ref().is_some_and(text);
                    pending_workspace = Some(*row);
                    if show_all || status.is_none() && workspace_matches {
                        pending_endpoint.take().into_iter().for_each(&mut append);
                        pending_workspace.take().into_iter().for_each(&mut append);
                    }
                }
                NavigatorSearchEntry::Tab(label) => {
                    tab_matches = workspace_matches || text(label);
                }
                NavigatorSearchEntry::Pane { row, fields } => {
                    if status.is_none_or(|status| self.source.rows[*row].status == Some(status))
                        && (tab_matches || self.source.fields[fields.clone()].iter().any(text))
                    {
                        pending_endpoint.take().into_iter().for_each(&mut append);
                        pending_workspace.take().into_iter().for_each(&mut append);
                        append(*row);
                    }
                }
            }
        }
    }

    pub(super) fn len(&self) -> usize {
        self.visible.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.visible.is_empty()
    }

    pub(super) fn get(&self, index: usize) -> Option<&ClientNavigatorRow> {
        self.visible.get(index).map(|&row| &self.source.rows[row])
    }

    pub(super) fn iter(
        &self,
    ) -> impl DoubleEndedIterator<Item = &ClientNavigatorRow> + ExactSizeIterator {
        self.visible.iter().map(|&row| &self.source.rows[row])
    }

    pub(super) fn selected_index(&self, target: Option<&ClientNavigatorTarget>) -> Option<usize> {
        let Some(target) = target else {
            return self.first_pane.or_else(|| (!self.is_empty()).then_some(0));
        };
        // Keep identity when ordering or visibility changes. Sorting by source
        // index as a tiebreaker preserves the original first-visible match.
        let order = &self.source.target_order;
        let start =
            order.partition_point(|&index| self.source.rows[index].target.as_ref() < target);
        order[start..]
            .iter()
            .copied()
            .take_while(|&index| self.source.rows[index].target.as_ref() == target)
            .find_map(|index| self.visible_positions[index])
    }
}

impl NavigatorSource {
    fn fold_field(&mut self, value: &str) -> Range<usize> {
        let start = self.folded_text.len();
        if value.is_ascii() {
            self.folded_text.push_str(value);
            self.folded_text[start..].make_ascii_lowercase();
        } else {
            // Fold each complete Unicode field, preserving context such as final sigma.
            self.folded_text.push_str(&value.to_lowercase());
        }
        start..self.folded_text.len()
    }

    fn build(endpoints: &[ClientShellEndpoint], active: &ClientEndpointId) -> Self {
        use crate::api::schema::AgentStatus;
        use std::sync::Arc;

        let federated = endpoints.len() > 1;
        let depth_offset = u8::from(federated);
        let mut source = Self::default();
        let mut machine_statuses = HashMap::new();

        for endpoint in endpoints {
            let stale = endpoint.status != ClientEndpointStatus::Online;
            let row = federated.then(|| {
                let index = source.rows.len();
                source.rows.push(ClientNavigatorRow {
                    depth: 0,
                    label: endpoint.label.clone(),
                    meta: String::new(),
                    detail: ClientNavigatorDetail::Empty,
                    agent: None,
                    status: None,
                    machine_status: (!endpoint.endpoint_id.is_local()).then(|| {
                        *machine_statuses
                            .entry(&endpoint.endpoint_id)
                            .or_insert(endpoint.status)
                    }),
                    stale,
                    current: false,
                    target: Arc::new(ClientNavigatorTarget::Machine {
                        endpoint_id: endpoint.endpoint_id.clone(),
                    }),
                });
                index
            });
            let label = source.fold_field(&endpoint.label);
            source
                .search
                .push(NavigatorSearchEntry::Machine { row, label });

            let Some(snapshot) = endpoint.snapshot.as_deref() else {
                continue;
            };
            let agents = snapshot
                .agents
                .iter()
                .map(|agent| (agent.pane_id.as_str(), agent))
                .collect::<HashMap<_, _>>();
            // Bucket in snapshot order so interleaved entries and overlapping
            // IDs on other endpoints retain their original navigation order.
            let mut tabs_by_workspace = HashMap::new();
            for tab in &snapshot.tabs {
                tabs_by_workspace
                    .entry(tab.workspace_id.as_str())
                    .or_insert_with(Vec::new)
                    .push(tab);
            }
            let mut panes_by_tab = HashMap::new();
            for pane in &snapshot.panes {
                panes_by_tab
                    .entry(pane.tab_id.as_str())
                    .or_insert_with(Vec::new)
                    .push(pane);
            }
            for workspace in &snapshot.workspaces {
                let row = source.rows.len();
                source.rows.push(ClientNavigatorRow {
                    depth: depth_offset,
                    label: workspace.label.clone(),
                    meta: workspace.branch.clone().unwrap_or_default(),
                    detail: ClientNavigatorDetail::Workspace(workspace.new_workspace_cwd.clone()),
                    agent: None,
                    status: None,
                    machine_status: None,
                    stale,
                    current: false,
                    target: Arc::new(ClientNavigatorTarget::Workspace {
                        endpoint_id: endpoint.endpoint_id.clone(),
                        workspace_id: workspace.workspace_id.clone(),
                    }),
                });
                let label = source.fold_field(&workspace.label);
                let branch = workspace
                    .branch
                    .as_deref()
                    .map(|branch| source.fold_field(branch));
                source
                    .search
                    .push(NavigatorSearchEntry::Workspace { row, label, branch });
                let workspace_tabs = tabs_by_workspace
                    .get(workspace.workspace_id.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let mut workspace_detail = None;
                for tab in workspace_tabs {
                    let Some(tab_panes) = panes_by_tab.get(tab.tab_id.as_str()) else {
                        continue;
                    };
                    let label = source.fold_field(&tab.label);
                    source.search.push(NavigatorSearchEntry::Tab(label));
                    let workspace_detail = workspace_detail
                        .get_or_insert_with(|| Arc::<str>::from(workspace.label.as_str()));
                    let tab_detail = Arc::<str>::from(tab.label.as_str());
                    let tab_name = (tab.custom_label || tab.label.parse::<usize>().is_err())
                        .then_some(tab.label.as_str());
                    for (index, pane) in tab_panes.iter().enumerate() {
                        let agent = agents.get(pane.pane_id.as_str()).copied();
                        let status = agent.map_or(AgentStatus::Unknown, |agent| agent.agent_status);
                        let display_agent = agent.and_then(|agent| agent.display_agent.as_deref());
                        let agent_kind = agent
                            .and_then(|agent| agent.agent.as_deref())
                            .or(display_agent);
                        let name = pane
                            .label
                            .as_deref()
                            .or_else(|| agent.and_then(|agent| agent.name.as_deref()));
                        let title = agent.and_then(|agent| {
                            agent
                                .title
                                .as_deref()
                                .or(agent.terminal_title_stripped.as_deref())
                        });
                        let label = if tab_panes.len() == 1 {
                            match name.or(tab_name).or(title) {
                                Some(label) => label.to_owned(),
                                None if workspace_tabs.len() > 1 => {
                                    format!("{} · {}", agent_kind.unwrap_or("terminal"), tab.label)
                                }
                                None => workspace.label.clone(),
                            }
                        } else {
                            let pane_name = name.or(title).or(agent_kind).unwrap_or("terminal");
                            match tab_name {
                                Some(tab_name) if tab_name != pane_name => {
                                    format!("{tab_name} · {pane_name} · {}", index + 1)
                                }
                                _ => format!("{pane_name} · {}", index + 1),
                            }
                        };
                        let cwd = pane.cwd.as_deref();
                        let meta = pane.foreground_cwd.as_deref().or(cwd).unwrap_or_default();
                        let field_start = source.fields.len();
                        for field in [
                            Some(label.as_str()),
                            Some(meta),
                            cwd.filter(|&cwd| cwd != meta),
                            agent_kind,
                            title,
                            display_agent.filter(|&display| Some(display) != agent_kind),
                            Some(pane.pane_id.as_str()),
                        ]
                        .into_iter()
                        .flatten()
                        .filter(|value| !value.is_empty())
                        {
                            let folded = source.fold_field(field);
                            source.fields.push(folded);
                        }
                        let row = source.rows.len();
                        source.rows.push(ClientNavigatorRow {
                            depth: 1 + depth_offset,
                            label,
                            meta: meta.to_owned(),
                            detail: ClientNavigatorDetail::Pane {
                                workspace: Arc::clone(workspace_detail),
                                tab: Arc::clone(&tab_detail),
                            },
                            agent: agent_kind.map(str::to_owned),
                            status: Some(status),
                            machine_status: None,
                            stale,
                            current: &endpoint.endpoint_id == active
                                && snapshot.focused_pane_id.as_deref() == Some(&pane.pane_id),
                            target: Arc::new(ClientNavigatorTarget::Pane {
                                endpoint_id: endpoint.endpoint_id.clone(),
                                pane_id: pane.pane_id.clone(),
                            }),
                        });
                        source.search.push(NavigatorSearchEntry::Pane {
                            row,
                            fields: field_start..source.fields.len(),
                        });
                    }
                }
            }
        }
        source.target_order = (0..source.rows.len()).collect();
        source.target_order.sort_unstable_by(|a, b| {
            source.rows[*a]
                .target
                .cmp(&source.rows[*b].target)
                .then_with(|| a.cmp(b))
        });
        source
    }
}

#[cfg(test)]
pub(super) fn navigator_rows(
    endpoints: &[ClientShellEndpoint],
    active: &ClientEndpointId,
    navigator: &ClientNavigatorOverlay,
) -> Vec<ClientNavigatorRow> {
    let mut model = NavigatorModel::default();
    model.refresh(endpoints, active, &navigator.query, navigator.filter);
    model.iter().cloned().collect()
}

#[cfg(test)]
pub(super) fn navigator_selected_index(
    rows: &[ClientNavigatorRow],
    navigator: &ClientNavigatorOverlay,
) -> Option<usize> {
    match navigator.selected.as_deref() {
        Some(target) => rows.iter().position(|row| row.target.as_ref() == target),
        None => rows
            .iter()
            .position(|row| matches!(row.target.as_ref(), ClientNavigatorTarget::Pane { .. }))
            .or_else(|| (!rows.is_empty()).then_some(0)),
    }
}

#[cfg(test)]
pub(super) fn selected_navigator_target(
    rows: &[ClientNavigatorRow],
    navigator: &ClientNavigatorOverlay,
) -> Option<ClientNavigatorTarget> {
    navigator_selected_index(rows, navigator).map(|index| rows[index].target.as_ref().clone())
}
