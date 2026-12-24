use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::sync::{atomic::AtomicU64, Arc, Weak};
use std::time::{Duration, Instant};

use super::{app, protocol, sorted_pairs, tab_bar_right, ClientShellLocation, ShellProjection};
use crate::app::state::{AgentPanelSort, TabBarStatusSegment};
use crate::config::NewTerminalCwdConfig;
use crate::layout::{Node, PaneId};
use crate::pane::PaneState;
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState};
use protocol::ClientShellSnapshot;
use serde::Serialize;

// Prompt/OSC output invalidates immediately. Processes can also chdir without
// writing to the PTY; keep probing those on subsequent full renders.
const SILENT_CWD_SAMPLE_INTERVAL: Duration = Duration::from_millis(100);

// BSP order breaks ties with the same stable ordering used by the agent list.
pub(super) type AgentRank = (Reverse<u8>, Reverse<Option<u64>>, usize);

pub(super) struct PaneInputs {
    id: PaneId,
    number: usize,
    terminal: TerminalId,
    status: (crate::detect::AgentState, bool),
    agent: Option<usize>,
    completion: Option<u64>,
    state_change_seq: Option<u64>,
    runtime: Option<Weak<AtomicU64>>,
    content_seq: u64,
    sampled: Instant,
    reported_or_launch_cwd: PathBuf,
    pub(super) cwd: PathBuf,
    pub(super) foreground_cwd: Option<PathBuf>,
}

impl PaneInputs {
    pub(super) fn id(&self) -> PaneId {
        self.id
    }

    pub(super) fn rank(&self) -> Option<AgentRank> {
        Some((
            Reverse(priority(status(self.status.0, self.status.1))),
            Reverse(self.state_change_seq),
            self.agent?,
        ))
    }

    pub(super) fn new(
        id: PaneId,
        number: usize,
        pane: &PaneState,
        terminal: &TerminalState,
        runtime: Option<&TerminalRuntime>,
        agent: Option<usize>,
        identity_cwd: Option<(&Path, Option<PathBuf>)>,
    ) -> Self {
        let sampled = Instant::now();
        let content_seq = runtime.map_or(0, TerminalRuntime::content_seq);
        let (cwd, foreground_cwd) = match identity_cwd {
            Some((cwd, foreground)) => (Some(cwd.to_owned()), foreground),
            None => runtime
                .map(TerminalRuntime::projected_cwds)
                .unwrap_or_default(),
        };
        Self {
            id,
            number,
            terminal: pane.attached_terminal_id.clone(),
            status: (terminal.state, pane.seen),
            agent,
            completion: terminal.last_agent_completion_seq,
            state_change_seq: terminal.last_agent_state_change_seq,
            runtime: runtime.map(TerminalRuntime::content_identity),
            content_seq,
            sampled,
            reported_or_launch_cwd: terminal.cwd.clone(),
            cwd: cwd.unwrap_or_else(|| terminal.cwd.clone()),
            foreground_cwd,
        }
    }

    fn refresh_cwd(
        &mut self,
        terminal: &TerminalState,
        runtimes: &crate::terminal::TerminalRuntimeRegistry,
        now: Instant,
    ) -> (bool, bool) {
        // TerminalCwdReported already schedules a generic render and updates
        // this field, even if processing OSC 7 did not change terminal cells.
        let reported_changed = self.reported_or_launch_cwd.as_os_str() != terminal.cwd.as_os_str();
        if reported_changed {
            self.reported_or_launch_cwd.clone_from(&terminal.cwd);
        }
        let runtime = runtimes.get(&self.terminal);
        let (cwd, foreground) = if let Some(runtime) = runtime {
            let seq = runtime.content_seq();
            let runtime_changed = self
                .runtime
                .as_ref()
                .is_none_or(|prev| !runtime.matches_content_identity(prev));
            if !reported_changed
                && !runtime_changed
                && seq == self.content_seq
                && now.saturating_duration_since(self.sampled) < SILENT_CWD_SAMPLE_INTERVAL
            {
                return (false, false);
            }
            if runtime_changed {
                self.runtime = Some(runtime.content_identity());
            }
            self.content_seq = seq;
            self.sampled = now;
            #[cfg(test)]
            CWD_PROBES.with(|count| count.set(count.get() + 1));
            runtime.projected_cwds()
        } else {
            if self.runtime.is_none() && !reported_changed {
                return (false, false);
            }
            self.runtime = None;
            (None, None)
        };
        let cwd = cwd.as_ref().unwrap_or(&terminal.cwd);
        let changed = self.cwd.as_os_str() != cwd.as_os_str()
            || self.foreground_cwd.as_deref().map(Path::as_os_str)
                != foreground.as_deref().map(Path::as_os_str);
        if changed {
            self.cwd.clone_from(cwd);
            self.foreground_cwd = foreground;
        }
        (true, changed)
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static AGENT_ROWS_REBUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static DIRTY_PANES_VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static CWD_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Follow the BSP's leaf order without allocating a pane-id vector per tab.
fn visit_leaves(node: &Node, visit: &mut impl FnMut(PaneId) -> bool) -> bool {
    match node {
        Node::Pane(id) => visit(*id),
        Node::Split { first, second, .. } => {
            visit_leaves(first, visit) && visit_leaves(second, visit)
        }
    }
}

fn replace<T: PartialEq>(current: &mut T, next: T) -> bool {
    if *current == next {
        return false;
    }
    *current = next;
    true
}

impl ShellProjection {
    pub(in crate::server) fn refresh(&mut self, app: &app::App) {
        if !self.refresh_rows(app) {
            *self = Self::new(app, &self.snapshot.boot_id);
        }
    }

    /// Update a named row and its attention aggregates without touching cwd or layout.
    /// The scheduler falls back to the full projection on structural or surface changes.
    pub(in crate::server) fn refresh_dirty_pane(
        &mut self,
        app: &app::App,
        pane_id: PaneId,
    ) -> bool {
        let state = &app.state;
        if self.agent_view.is_some()
            || state.agent_view_override.is_some()
            || self.agent_panel_sort != state.agent_panel_sort
        {
            return false;
        }
        let Some(&(ti, pi)) = self.pane_rows.get(&pane_id) else {
            return false;
        };
        #[cfg(test)]
        DIRTY_PANES_VISITED.with(|count| count.set(count.get() + 1));
        let tab_row = &mut self.tabs[ti];
        let wi = tab_row.workspace_idx;
        let Some(ws) = state
            .workspaces
            .get(wi)
            .filter(|ws| ws.id == self.snapshot.workspaces[wi].workspace_id)
        else {
            return false;
        };
        let Some(tab) = ws
            .tabs
            .get(tab_row.tab_idx)
            .filter(|tab| tab.number == self.snapshot.tabs[ti].number)
        else {
            return false;
        };
        let input = &mut self.inputs[pi];
        let Some(pane) = tab
            .panes
            .get(&pane_id)
            .filter(|pane| pane.attached_terminal_id == input.terminal)
        else {
            return false;
        };
        let Some(terminal) = state.terminals.get(&input.terminal) else {
            return false;
        };
        let label = terminal.effective_agent_label();
        if input.agent.is_some() != (terminal.agent_name.is_some() || label.is_some()) {
            return false;
        }
        let new_status = status(terminal.state, pane.seen);
        let old_status = status(input.status.0, input.status.1);
        if let (Some(order), Some(old_rank)) = (&mut self.priority_order, input.rank()) {
            let new_rank = (
                Reverse(priority(new_status)),
                Reverse(terminal.last_agent_state_change_seq),
                old_rank.2,
            );
            if old_rank != new_rank {
                order.remove(&old_rank);
                order.insert(new_rank);
                self.priority_order_dirty = true;
            }
        }

        input.status = (terminal.state, pane.seen);
        input.state_change_seq = terminal.last_agent_state_change_seq;
        let mut changed = false;
        if new_status != old_status {
            change_count(&mut tab_row.status_counts, old_status, new_status);
            let old_tab = self.snapshot.tabs[ti].agent_status;
            let new_tab = aggregate(&tab_row.status_counts);
            if old_tab != new_tab {
                self.snapshot.tabs[ti].agent_status = new_tab;
                self.rows.tabs[ti] = None;
                changed = true;
                let counts = &mut self.workspaces[wi].status_counts;
                change_count(counts, old_tab, new_tab);
                let new_workspace = aggregate(counts);
                if replace(
                    &mut self.snapshot.workspaces[wi].agent_status,
                    new_workspace,
                ) {
                    self.rows.workspaces[wi] = None;
                }
            }
        }
        if let Some(ai) = input.agent {
            let agent = &mut self.snapshot.agents[ai];
            let presentation_changed = !terminal.presentation_matches(
                agent.title.as_deref(),
                agent.display_agent.as_deref(),
                &agent.state_labels,
                Instant::now(),
            );
            let tokens_changed = !terminal.metadata_tokens.matches_sorted(&agent.tokens);
            let seq = input.state_change_seq.unwrap_or(0);
            if agent.agent_status != new_status
                || agent.state_change_seq != seq
                || agent.name != terminal.agent_name
                || agent.agent.as_deref() != label
                || presentation_changed
                || tokens_changed
            {
                #[cfg(test)]
                AGENT_ROWS_REBUILT.with(|count| count.set(count.get() + 1));
                agent.agent_status = new_status;
                agent.state_change_seq = seq;
                agent.name.clone_from(&terminal.agent_name);
                if agent.agent.as_deref() != label {
                    agent.agent = label.map(str::to_owned);
                }
                if presentation_changed {
                    let presentation = terminal.effective_presentation();
                    agent.title = presentation.title;
                    agent.display_agent = presentation.display_agent;
                    agent.state_labels = sorted_pairs(presentation.state_labels);
                }
                if tokens_changed {
                    agent.tokens = sorted_pairs(terminal.metadata_tokens.values());
                }
                self.rows.agents[ai] = None;
                changed = true;
            }
            if replace(&mut input.completion, terminal.last_agent_completion_seq) {
                let pane_id = &self.snapshot.panes[pi].pane_id;
                if let Some(seq) = input.completion {
                    self.completions.completions.insert(pane_id.clone(), seq);
                } else {
                    self.completions.completions.remove(pane_id);
                }
            }
        }
        if changed {
            self.invalidate_encoded_locations();
        }
        true
    }

    fn invalidate_encoded_locations(&mut self) {
        for prepared in &mut self.wires {
            prepared.bytes = None;
        }
    }

    pub(in crate::server) fn has_prepared_location(
        &self,
        location: Option<&ClientShellLocation>,
    ) -> bool {
        self.fixed_launch_cwd.is_some()
            || self.prepared_location.get().map(Option::as_ref) == Some(location)
            || self
                .wires
                .iter()
                .any(|prepared| prepared.location.as_ref() == location)
    }

    // Projection inputs: ordered workspace ids and tabs, public pane numbers and ordered BSP
    // leaves, root/focused pane and terminal attachments, app/workspace default focus,
    // pane seen and mouse policy, terminal labels/status/sequence/completion/presentation/tokens,
    // live PTY cwd/group cwd (including OSC cwd), workspace identity/name/branch/git/worktree/tokens,
    // tab label/zoom, agent view and sort, and global settings/announcements/commands below.
    // Compare source fields rather than trusting the persistence or API event revision: e.g. a
    // raw terminal title, client-local navigation and timer expiry need not increment either.
    // A changed row invalidates its JSON; changes to identity, membership or focus topology
    // rebuild the template. prepare() adds the per-client location and config diagnostic.
    fn refresh_rows(&mut self, app: &app::App) -> bool {
        let state = &app.state;
        if state.workspaces.len() != self.workspaces.len() {
            return false;
        }
        let now = Instant::now();
        let mut changed = false;
        let mut location_changed = replace(
            &mut self.default_workspace,
            state.active.filter(|&i| i < state.workspaces.len()),
        );
        let mut order_changed = location_changed && state.agent_view_override.is_some();
        let mut tab_i = 0;
        for (wi, ws) in state.workspaces.iter().enumerate() {
            let ws_meta = &mut self.workspaces[wi];
            let ws_row = &mut self.snapshot.workspaces[wi];
            if ws.id != ws_row.workspace_id || tab_i != ws_meta.first_tab {
                return false;
            }
            let default_tab = ws.tabs.get(ws.active_tab).map(|_| tab_i + ws.active_tab);
            if ws_meta.default_tab != default_tab {
                ws_meta.default_tab = default_tab;
                ws_meta.default_tab_id = crate::workspace::public_tab_id_for_number(
                    &ws.id,
                    ws.tabs
                        .get(ws.active_tab)
                        .map_or(ws.active_tab + 1, |tab| tab.number),
                );
                location_changed = true;
                order_changed |= state.agent_view_override.is_some();
            }
            let mut workspace_status = crate::api::schema::AgentStatus::Unknown;
            ws_meta.status_counts = [0; 5];
            let mut identity_changed = false;
            for (ti, tab) in ws.tabs.iter().enumerate() {
                let Some((meta, row)) = self
                    .tabs
                    .get_mut(tab_i)
                    .zip(self.snapshot.tabs.get_mut(tab_i))
                else {
                    return false;
                };
                if meta.workspace_idx != wi
                    || meta.tab_idx != ti
                    || tab.number != row.number
                    || tab.root_pane != meta.root_pane
                    || tab.layout.focused() != meta.focused
                    || tab.panes.len() != meta.end_pane - meta.first_pane
                {
                    return false;
                }
                let mut pi = meta.first_pane;
                meta.status_counts = [0; 5];
                let mut tab_status = crate::api::schema::AgentStatus::Unknown;
                let matches = visit_leaves(tab.layout.root(), &mut |pane_id| {
                    if pi == meta.end_pane {
                        return false;
                    }
                    let input = &mut self.inputs[pi];
                    if input.id != pane_id || ws.public_pane_number(pane_id) != Some(input.number) {
                        return false;
                    }
                    let Some(pane) = tab.panes.get(&pane_id) else {
                        return false;
                    };
                    if pane.attached_terminal_id != input.terminal {
                        return false;
                    }
                    let Some(terminal) = state.terminals.get(&input.terminal) else {
                        return false;
                    };
                    let label = terminal.effective_agent_label();
                    if input.agent.is_some() != (terminal.agent_name.is_some() || label.is_some()) {
                        return false;
                    }
                    let row = &mut self.snapshot.panes[pi];
                    let (sampled, cwd_changed) =
                        input.refresh_cwd(terminal, &app.terminal_runtimes, now);
                    if sampled && meta.pane_row == Some(pi) && self.fixed_launch_cwd.is_none() {
                        meta.follow_cwd.take();
                        location_changed = true;
                    }
                    if ti == 0
                        && pane_id == tab.root_pane
                        && input.cwd.as_os_str() != ws_meta.identity_path.as_os_str()
                    {
                        ws_meta.identity_path.clone_from(&input.cwd);
                        ws_meta.identity_cwd = input.cwd.display().to_string();
                        identity_changed = true;
                        location_changed = true;
                    }
                    if cwd_changed
                        || row.label != terminal.manual_label
                        || row.right_click_passthrough != pane.right_click_passthrough
                    {
                        if cwd_changed {
                            row.cwd = Some(input.cwd.display().to_string());
                            row.foreground_cwd = input
                                .foreground_cwd
                                .as_ref()
                                .map(|cwd| cwd.display().to_string());
                        }
                        row.label.clone_from(&terminal.manual_label);
                        row.right_click_passthrough = pane.right_click_passthrough;
                        self.rows.panes[pi] = None;
                        changed = true;
                    }
                    pi += 1;
                    let status_changed = replace(&mut input.status, (terminal.state, pane.seen));
                    let pane_status = status(terminal.state, pane.seen);
                    meta.status_counts[usize::from(priority(pane_status))] += 1;
                    if priority(pane_status) > priority(tab_status) {
                        tab_status = pane_status;
                    }
                    if let Some(ai) = input.agent {
                        let agent = &mut self.snapshot.agents[ai];
                        let seq_changed = replace(
                            &mut input.state_change_seq,
                            terminal.last_agent_state_change_seq,
                        );
                        let tokens_changed =
                            !terminal.metadata_tokens.matches_sorted(&agent.tokens);
                        let order_inputs_changed = status_changed || seq_changed;
                        order_changed |= (order_inputs_changed
                            && state.agent_panel_sort == AgentPanelSort::Priority)
                            || (state.agent_view_override.is_some()
                                && (order_inputs_changed
                                    || tokens_changed
                                    || agent.agent.as_deref() != label));
                        let presentation_changed = !terminal.presentation_matches(
                            agent.title.as_deref(),
                            agent.display_agent.as_deref(),
                            &agent.state_labels,
                            now,
                        );
                        if order_inputs_changed
                            || tokens_changed
                            || agent.name != terminal.agent_name
                            || agent.agent.as_deref() != label
                            || agent.terminal_title != terminal.terminal_title
                            || presentation_changed
                        {
                            #[cfg(test)]
                            AGENT_ROWS_REBUILT.with(|count| count.set(count.get() + 1));
                            agent.name.clone_from(&terminal.agent_name);
                            if agent.agent.as_deref() != label {
                                agent.agent = label.map(str::to_owned);
                            }
                            if agent.terminal_title != terminal.terminal_title {
                                agent.terminal_title.clone_from(&terminal.terminal_title);
                                agent.terminal_title_stripped = terminal.terminal_title_stripped();
                            }
                            if presentation_changed {
                                let presentation = terminal.effective_presentation();
                                agent.title = presentation.title;
                                agent.display_agent = presentation.display_agent;
                                agent.state_labels = sorted_pairs(presentation.state_labels);
                            }
                            if tokens_changed {
                                agent.tokens = sorted_pairs(terminal.metadata_tokens.values());
                            }
                            agent.agent_status = pane_status;
                            agent.state_change_seq = input.state_change_seq.unwrap_or(0);
                            self.rows.agents[ai] = None;
                            changed = true;
                        }
                        if replace(&mut input.completion, terminal.last_agent_completion_seq) {
                            if let Some(seq) = input.completion {
                                self.completions
                                    .completions
                                    .insert(row.pane_id.clone(), seq);
                            } else {
                                self.completions.completions.remove(&row.pane_id);
                            }
                        }
                    }
                    true
                });
                if !matches || pi != meta.end_pane {
                    return false;
                }
                let mut row_changed = replace(&mut row.agent_status, tab_status);
                ws_meta.status_counts[usize::from(priority(tab_status))] += 1;
                if priority(tab_status) > priority(workspace_status) {
                    workspace_status = tab_status;
                }
                if row.custom_label != tab.custom_name.is_some()
                    || tab
                        .custom_name
                        .as_ref()
                        .is_some_and(|name| *name != row.label)
                {
                    row.label = tab
                        .custom_name
                        .clone()
                        .unwrap_or_else(|| (ti + 1).to_string());
                    row.custom_label = tab.custom_name.is_some();
                    row_changed = true;
                }
                if replace(&mut row.zoomed, tab.zoomed) {
                    row_changed = true;
                    location_changed = true;
                }
                if row_changed {
                    self.rows.tabs[tab_i] = None;
                    changed = true;
                }
                tab_i += 1;
            }
            if ws.tabs.is_empty() || !ws.tabs[0].panes.contains_key(&ws.tabs[0].root_pane) {
                return false;
            }
            let label_from_cached_identity = ws.cached_identity_cwd == ws_meta.identity_path;
            let cached_identity_changed = replace(
                &mut ws_meta.label_from_cached_identity,
                label_from_cached_identity,
            );
            let label = match &ws.custom_name {
                Some(name) if ws_row.custom_label && *name == ws_row.label => None,
                Some(name) => Some(name.clone()),
                None if label_from_cached_identity => {
                    (ws_row.label != ws.cached_auto_label).then(|| ws.cached_auto_label.clone())
                }
                None if ws_row.custom_label || identity_changed || cached_identity_changed => {
                    Some(ws.automatic_display_name_for_cwd(&ws_meta.identity_path))
                }
                None => None,
            };
            let mut row_changed = replace(&mut ws_row.custom_label, ws.custom_name.is_some());
            if let Some(label) = label {
                row_changed |= replace(&mut ws_row.label, label);
            }
            if ws_row.branch != ws.cached_git_branch {
                ws_row.branch.clone_from(&ws.cached_git_branch);
                row_changed = true;
            }
            row_changed |= replace(&mut ws_row.git_ahead_behind, ws.git_ahead_behind());
            if !ws.metadata_tokens.matches_sorted(&ws_row.tokens) {
                ws_row.tokens = sorted_pairs(ws.metadata_tokens.values());
                row_changed = true;
            }
            let worktree = ws.worktree_space();
            if match (&ws_row.worktree, worktree) {
                (Some(row), Some(space)) => {
                    row.key != space.key
                        || row.label != space.label
                        || row.is_linked_worktree != space.is_linked_worktree
                }
                (None, None) => false,
                _ => true,
            } {
                ws_row.worktree = worktree.map(|space| protocol::ClientShellWorktree {
                    key: space.key.clone(),
                    label: space.label.clone(),
                    is_linked_worktree: space.is_linked_worktree,
                });
                row_changed = true;
            }
            row_changed |= replace(&mut ws_row.agent_status, workspace_status);
            if row_changed {
                self.rows.workspaces[wi] = None;
                changed = true;
            }
        }
        if tab_i != self.tabs.len() {
            return false;
        }
        let fixed = (!matches!(state.new_terminal_cwd, NewTerminalCwdConfig::Follow))
            .then(|| app.resolve_new_terminal_cwd(None).display().to_string());
        if replace(&mut self.fixed_launch_cwd, fixed) {
            for workspace in &mut self.workspaces {
                workspace.identity_cwd = workspace.identity_path.display().to_string();
            }
            for tab in &mut self.tabs {
                tab.follow_cwd.take();
            }
            location_changed = true;
        }
        if self.agent_view != state.agent_view_override {
            self.agent_view.clone_from(&state.agent_view_override);
            self.snapshot.agent_view_label = self
                .agent_view
                .as_ref()
                .map(|view| view.label.clone().unwrap_or_else(|| "filtered".to_owned()));
            changed = true;
            order_changed = true;
        }
        order_changed |= replace(&mut self.agent_panel_sort, state.agent_panel_sort);
        if order_changed || self.priority_order_dirty {
            self.priority_order_dirty = false;
            self.priority_order = (self.agent_view.is_none()
                && self.agent_panel_sort == AgentPanelSort::Priority)
                .then(|| self.inputs.iter().filter_map(PaneInputs::rank).collect());
            let order = if self.agent_view.is_some() {
                // Overrides have arbitrary filters, order fields and current-location context.
                crate::ui::agent_panel_entries_from(state, &app.terminal_runtimes)
                    .into_iter()
                    .filter_map(|entry| app.public_pane_id(entry.ws_idx, entry.pane_id))
                    .collect()
            } else if let Some(order) = &self.priority_order {
                order
                    .iter()
                    .map(|&(_, _, ai)| self.snapshot.agents[ai].pane_id.clone())
                    .collect()
            } else {
                self.snapshot
                    .agents
                    .iter()
                    .map(|agent| agent.pane_id.clone())
                    .collect()
            };
            if replace(&mut self.snapshot.agent_order, order) {
                self.rows.agent_order = None;
                changed = true;
            }
        }
        changed |= self.refresh_header(app);
        if location_changed {
            self.prepared_location.take();
        }
        if changed || location_changed {
            self.wires.clear();
        }
        true
    }

    fn refresh_header(&mut self, app: &app::App) -> bool {
        let state = &app.state;
        let snapshot = &mut self.snapshot;
        let mut changed = false;
        macro_rules! copy_if_changed {
            ($field:ident, $value:expr) => {{
                let value = $value;
                if &snapshot.$field != value {
                    snapshot.$field.clone_from(value);
                    changed = true;
                }
            }};
        }
        copy_if_changed!(update_available, &state.update_available);
        copy_if_changed!(update_install_command, &state.update_install_command);
        copy_if_changed!(tab_bar_right_separator, &state.tab_bar_right_separator);
        let profile = app.client_shell_keybindings_profile();
        if snapshot.server_keybindings_toml.as_deref() != profile {
            snapshot.server_keybindings_toml = profile.map(str::to_owned);
            changed = true;
        }
        changed |= replace(
            &mut snapshot.latest_release_notes_available,
            state.latest_release_notes_available,
        );
        changed |= replace(
            &mut snapshot.integration_updates_available,
            state.integration_updates_available(),
        );
        let dir = state.worktree_directory.to_string_lossy();
        if snapshot.worktree_directory != dir {
            snapshot.worktree_directory = dir.into_owned();
            changed = true;
        }
        let announcement = state.product_announcement.as_ref();
        if match (&snapshot.product_announcement, announcement) {
            (Some(old), Some(new)) => {
                old.version != new.version
                    || old.id != new.id
                    || old.title != new.title
                    || old.body != new.body
                    || old.preview != new.preview
            }
            (None, None) => false,
            _ => true,
        } {
            snapshot.product_announcement =
                announcement.map(|new| protocol::ClientShellProductAnnouncement {
                    version: new.version.clone(),
                    id: new.id.clone(),
                    title: new.title.clone(),
                    body: new.body.clone(),
                    preview: new.preview,
                });
            changed = true;
        }
        let notes = state.latest_release_notes.as_ref();
        if match (&snapshot.release_notes, notes) {
            (Some(old), Some(new)) => {
                old.version != new.version || old.body != new.body || old.preview != new.preview
            }
            (None, None) => false,
            _ => true,
        } {
            snapshot.release_notes = notes.map(|new| protocol::ClientShellReleaseNotes {
                version: new.version.clone(),
                body: new.body.clone(),
                preview: new.preview,
            });
            changed = true;
        }
        if !matches_segments(&snapshot.tab_bar_right, &state.tab_bar_right, self.zoomed) {
            snapshot.tab_bar_right = tab_bar_right(app, self.zoomed);
            changed = true;
        }
        if !matches_segments(
            &self.alternate_tab_bar_right,
            &state.tab_bar_right,
            !self.zoomed,
        ) {
            self.alternate_tab_bar_right = tab_bar_right(app, !self.zoomed);
            changed = true;
        }
        if !app.client_shell_commands_match(&snapshot.commands) {
            snapshot.commands = app.client_shell_command_manifest();
            self.rows.commands = None;
            changed = true;
        }
        changed
    }

    pub(in crate::server) fn wire(
        &mut self,
        app: &app::App,
        diagnostic: Option<&str>,
        location: Option<&ClientShellLocation>,
    ) -> serde_json::Result<SnapshotBytes> {
        if std::mem::take(&mut self.priority_order_dirty) {
            if let Some(order) = self.priority_order.as_ref() {
                let ordered = order
                    .iter()
                    .map(|&(_, _, ai)| &self.snapshot.agents[ai].pane_id);
                if !ordered.clone().eq(&self.snapshot.agent_order) {
                    self.snapshot.agent_order = ordered.cloned().collect();
                    self.rows.agent_order = None;
                    self.invalidate_encoded_locations();
                }
            }
        }
        let previous = self.wires.iter().position(|prepared| {
            prepared.location.as_ref() == location && prepared.diagnostic.as_deref() == diagnostic
        });
        if let Some(bytes) = previous.and_then(|index| self.wires[index].bytes.as_ref()) {
            return Ok(bytes.clone());
        }
        self.prepare(app, 0, diagnostic, location);
        let bytes = self.rows.encode(&self.snapshot)?;
        if let Some(index) = previous {
            self.wires[index].bytes = Some(bytes.clone());
            return Ok(bytes);
        }
        // Most viewers share the controlling client's workspace/tab selection. Bound
        // this cache even if a succession of clients use entirely different views.
        if self.wires.len() == 8 {
            self.wires.remove(0);
        }
        self.wires.push(PreparedWire {
            location: location.cloned(),
            diagnostic: diagnostic.map(str::to_owned),
            bytes: Some(bytes.clone()),
        });
        Ok(bytes)
    }

    pub(in crate::server) fn completions(&self) -> &protocol::endpoint::EndpointAgentCompletions {
        &self.completions
    }
}

fn matches_segments(
    rows: &[protocol::ClientShellTabStatusSegment],
    segments: &[TabBarStatusSegment],
    zoomed: bool,
) -> bool {
    let expected = segments.iter().filter_map(|segment| match segment {
        TabBarStatusSegment::Zoom if zoomed => Some(("ZOOM", true)),
        TabBarStatusSegment::Text(Some(text)) if !text.is_empty() => Some((text.as_str(), false)),
        _ => None,
    });
    rows.iter()
        .map(|row| (row.text.as_str(), row.accent))
        .eq(expected)
}

fn status(state: crate::detect::AgentState, seen: bool) -> crate::api::schema::AgentStatus {
    use crate::api::schema::AgentStatus;
    match state {
        crate::detect::AgentState::Unknown => AgentStatus::Unknown,
        crate::detect::AgentState::Idle if !seen => AgentStatus::Done,
        crate::detect::AgentState::Idle => AgentStatus::Idle,
        crate::detect::AgentState::Working => AgentStatus::Working,
        crate::detect::AgentState::Blocked => AgentStatus::Blocked,
    }
}

fn change_count(
    counts: &mut [usize; 5],
    from: crate::api::schema::AgentStatus,
    to: crate::api::schema::AgentStatus,
) {
    counts[usize::from(priority(from))] -= 1;
    counts[usize::from(priority(to))] += 1;
}

fn aggregate(counts: &[usize; 5]) -> crate::api::schema::AgentStatus {
    use crate::api::schema::AgentStatus::*;
    [Blocked, Done, Working, Idle, Unknown]
        .into_iter()
        .find(|&status| counts[usize::from(priority(status))] != 0)
        .unwrap_or(Unknown)
}

pub(super) fn priority(status: crate::api::schema::AgentStatus) -> u8 {
    use crate::api::schema::AgentStatus;
    match status {
        AgentStatus::Blocked => 4,
        AgentStatus::Done => 3,
        AgentStatus::Working => 2,
        AgentStatus::Idle => 1,
        AgentStatus::Unknown => 0,
    }
}

pub(super) struct PreparedWire {
    location: Option<ClientShellLocation>,
    diagnostic: Option<String>,
    bytes: Option<SnapshotBytes>,
}

// Canonical JSON has revision zero; revisions belong to connections. Identical
// locations share both this allocation and the framed replacement in render.rs.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SnapshotBytes(Arc<String>);

impl SnapshotBytes {
    pub(in crate::server) fn from_seed(
        snapshot: &ClientShellSnapshot,
    ) -> serde_json::Result<(Self, protocol::ServerMessage)> {
        let message = protocol::endpoint::snapshot_message(snapshot)?;
        let protocol::ServerMessage::EndpointControl { data, .. } = &message else {
            unreachable!("snapshot is an endpoint control message");
        };
        let mut json = data.clone();
        // boot_id is the sole field preceding revision. A quote inside that string
        // is escaped, so it cannot contain this JSON member delimiter.
        if let Some((start, end)) = revision_range(&json) {
            json.replace_range(start..end, "0");
        }
        Ok((Self(Arc::new(json)), message))
    }

    pub(in crate::server) fn same(&self, previous: &Self) -> bool {
        Arc::ptr_eq(&self.0, &previous.0) || self.0 == previous.0
    }

    pub(in crate::server) fn message(&self, revision: u64) -> protocol::ServerMessage {
        let (start, end) = revision_range(&self.0).expect("serialized snapshot revision");
        let mut data = String::with_capacity(self.0.len() + 19);
        data.push_str(&self.0[..start]);
        use std::fmt::Write;
        let _ = write!(&mut data, "{revision}");
        data.push_str(&self.0[end..]);
        protocol::ServerMessage::EndpointControl {
            kind: protocol::endpoint::ENDPOINT_SNAPSHOT_KIND.into(),
            data,
        }
    }
}

fn revision_range(json: &str) -> Option<(usize, usize)> {
    let marker = ",\"revision\":";
    let start = json.find(marker)? + marker.len();
    Some((start, start + json[start..].find(',')?))
}

pub(super) struct CachedRows {
    pub(super) workspaces: Vec<Option<String>>,
    pub(super) tabs: Vec<Option<String>>,
    pub(super) panes: Vec<Option<String>>,
    pub(super) agents: Vec<Option<String>>,
    agent_order: Option<String>,
    commands: Option<String>,
}

impl CachedRows {
    pub(super) fn new(snapshot: &ClientShellSnapshot) -> Self {
        Self {
            workspaces: vec![None; snapshot.workspaces.len()],
            tabs: vec![None; snapshot.tabs.len()],
            panes: vec![None; snapshot.panes.len()],
            agents: vec![None; snapshot.agents.len()],
            agent_order: None,
            commands: None,
        }
    }

    fn encode(&mut self, snapshot: &ClientShellSnapshot) -> serde_json::Result<SnapshotBytes> {
        // Keep the same field order as the frozen serde snapshot. Only the four
        // potentially large row arrays are streamed from their cached elements.
        macro_rules! header {
            ($($field:ident : $ty:ty),* $(,)?) => {{
                #[derive(Serialize)]
                struct Header<'a> { $($field: &'a $ty),* }
                serde_json::to_string(&Header { $($field: &snapshot.$field),* })?
            }};
        }
        let mut json = header! {
            boot_id: String,
            revision: u64,
            config_diagnostic: Option<String>,
            product_announcement: Option<protocol::ClientShellProductAnnouncement>,
            update_available: Option<String>,
            update_install_command: String,
            server_keybindings_toml: Option<String>,
            latest_release_notes_available: bool,
            integration_updates_available: bool,
            worktree_directory: String,
            release_notes: Option<protocol::ClientShellReleaseNotes>,
            focused_workspace_id: Option<String>,
            focused_tab_id: Option<String>,
            focused_pane_id: Option<String>,
            tab_bar_right: Vec<protocol::ClientShellTabStatusSegment>,
            tab_bar_right_separator: String,
            agent_view_label: Option<String>,
        };
        json.pop();
        json.push_str(",\"agent_order\":");
        append_serialized(&mut json, &mut self.agent_order, &snapshot.agent_order)?;
        append_rows(
            &mut json,
            ",\"workspaces\":[",
            &mut self.workspaces,
            &snapshot.workspaces,
        )?;
        append_rows(&mut json, ",\"tabs\":[", &mut self.tabs, &snapshot.tabs)?;
        append_rows(&mut json, ",\"panes\":[", &mut self.panes, &snapshot.panes)?;
        append_rows(
            &mut json,
            ",\"agents\":[",
            &mut self.agents,
            &snapshot.agents,
        )?;
        json.push_str(",\"commands\":");
        append_serialized(&mut json, &mut self.commands, &snapshot.commands)?;
        json.push('}');
        Ok(SnapshotBytes(Arc::new(json)))
    }
}

fn append_rows<T: Serialize>(
    json: &mut String,
    field: &str,
    cache: &mut [Option<String>],
    rows: &[T],
) -> serde_json::Result<()> {
    json.push_str(field);
    for (i, (cached, row)) in cache.iter_mut().zip(rows).enumerate() {
        if i > 0 {
            json.push(',');
        }
        append_serialized(json, cached, row)?;
    }
    json.push(']');
    Ok(())
}

fn append_serialized<T: Serialize>(
    json: &mut String,
    cache: &mut Option<String>,
    value: &T,
) -> serde_json::Result<()> {
    if cache.is_none() {
        *cache = Some(serde_json::to_string(value)?);
    }
    json.push_str(cache.as_deref().expect("serialized snapshot value"));
    Ok(())
}
