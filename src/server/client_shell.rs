use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{atomic::AtomicU64, Arc, OnceLock, Weak};

use ratatui::layout::Rect;

use crate::app;
use crate::config::NewTerminalCwdConfig;
use crate::protocol::{self, endpoint::EndpointAgentCompletions, FrameData};
use crate::server::clients::ClientShellLocation;
use crate::terminal::TerminalRuntime;

mod metadata;
pub(crate) use metadata::SnapshotBytes;
use metadata::{CachedRows, PaneInputs};

#[cfg(test)]
pub(super) fn snapshot(
    app: &app::App,
    boot_id: &str,
    revision: u64,
    config_diagnostic: Option<&str>,
    location: Option<&crate::server::clients::ClientShellLocation>,
) -> protocol::ClientShellSnapshot {
    snapshot_with_completions(app, boot_id, revision, config_diagnostic, location).0
}

pub(super) fn snapshot_with_completions(
    app: &app::App,
    boot_id: &str,
    revision: u64,
    config_diagnostic: Option<&str>,
    location: Option<&ClientShellLocation>,
) -> (protocol::ClientShellSnapshot, EndpointAgentCompletions) {
    let mut projection = ShellProjection::new(app, boot_id);
    projection.prepare(app, revision, config_diagnostic, location);
    (projection.snapshot, projection.completions)
}

struct WorkspaceProjection {
    first_tab: usize,
    default_tab: Option<usize>,
    default_tab_id: String,
    identity_cwd: String,
    identity_path: std::path::PathBuf,
    label_from_cached_identity: bool,
    status_counts: [usize; 5],
}

struct TabProjection {
    workspace_idx: usize,
    tab_idx: usize,
    root_pane: crate::layout::PaneId,
    focused: crate::layout::PaneId,
    first_pane: usize,
    end_pane: usize,
    pane_id: Option<String>,
    pane_row: Option<usize>,
    agent_row: Option<usize>,
    follow_cwd: OnceLock<Option<String>>,
    status_counts: [usize; 5],
}

#[cfg(test)]
thread_local! {
    pub(super) static SHELL_METADATA_BUILDS: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

// The wire-shaped template owns the shared metadata. Preparing a client only
// changes its focus, launch directories and revision, so equality checks can
// borrow the template and only a replacement needs an owned copy.
pub(super) struct ShellProjection {
    snapshot: protocol::ClientShellSnapshot,
    completions: EndpointAgentCompletions,
    workspaces: Vec<WorkspaceProjection>,
    tabs: Vec<TabProjection>,
    tab_rows: HashMap<String, usize>,
    default_workspace: Option<usize>,
    fixed_launch_cwd: Option<String>,
    focused_tab_row: Option<usize>,
    focused_pane_tab: Option<usize>,
    zoomed: bool,
    alternate_tab_bar_right: Vec<protocol::ClientShellTabStatusSegment>,
    prepared_location: OnceLock<Option<ClientShellLocation>>,
    inputs: Vec<PaneInputs>,
    pane_rows: HashMap<crate::layout::PaneId, (usize, usize)>,
    rows: CachedRows,
    wires: Vec<metadata::PreparedWire>,
    agent_view: Option<crate::api::schema::AgentViewSetParams>,
    agent_panel_sort: crate::app::state::AgentPanelSort,
    priority_order: Option<BTreeSet<metadata::AgentRank>>,
    priority_order_dirty: bool,
}

impl ShellProjection {
    pub(super) fn new(app: &app::App, boot_id: &str) -> Self {
        #[cfg(test)]
        SHELL_METADATA_BUILDS.with(|count| count.set(count.get() + 1));

        let mut workspaces = Vec::with_capacity(app.state.workspaces.len());
        let mut tabs = Vec::new();
        let mut tab_rows = HashMap::new();
        let mut shell_workspaces = Vec::with_capacity(app.state.workspaces.len());
        let mut shell_tabs = Vec::new();
        let mut panes = Vec::new();
        let mut inputs = Vec::new();
        let mut agents = Vec::new();
        let mut completions = BTreeMap::new();
        let fixed_launch_cwd =
            (!matches!(app.state.new_terminal_cwd, NewTerminalCwdConfig::Follow))
                .then(|| app.resolve_new_terminal_cwd(None).display().to_string());

        for (workspace_idx, workspace) in app.state.workspaces.iter().enumerate() {
            let (identity_cwd, mut identity_foreground) = workspace
                .projected_identity_cwds_from(&app.state.terminals, &app.terminal_runtimes);
            let info = app.workspace_info_with_cwd(workspace_idx, &identity_cwd);
            let first_tab = tabs.len();
            workspaces.push(WorkspaceProjection {
                first_tab,
                default_tab: workspace
                    .tabs
                    .get(workspace.active_tab)
                    .map(|_| first_tab + workspace.active_tab),
                default_tab_id: info.active_tab_id.clone(),
                identity_cwd: if fixed_launch_cwd.is_none() {
                    identity_cwd.display().to_string()
                } else {
                    String::new()
                },
                identity_path: identity_cwd.as_ref().to_owned(),
                label_from_cached_identity: identity_cwd.as_ref()
                    == workspace.cached_identity_cwd.as_path(),
                status_counts: [0; 5],
            });
            shell_workspaces.push(protocol::ClientShellWorkspace {
                workspace_id: info.workspace_id,
                active_tab_id: info.active_tab_id,
                new_workspace_cwd: String::new(),
                number: info.number,
                label: info.label,
                custom_label: workspace.custom_name.is_some(),
                branch: workspace.branch(),
                git_ahead_behind: workspace.git_ahead_behind(),
                tokens: sorted_pairs(info.tokens),
                worktree: info.worktree.map(|worktree| protocol::ClientShellWorktree {
                    key: worktree.repo_key,
                    label: worktree.repo_name,
                    is_linked_worktree: worktree.is_linked_worktree,
                }),
                focused: false,
                agent_status: info.agent_status,
            });
            for (tab_idx, tab) in workspace.tabs.iter().enumerate() {
                let Some(info) = app.tab_info(workspace_idx, tab_idx) else {
                    continue;
                };
                let focused = tab.layout.focused();
                let mut pane_row = None;
                let mut agent_row = None;
                let first_pane = panes.len();
                let mut status_counts = [0; 5];
                for pane_id in tab.layout.pane_ids() {
                    let Some(pane) = app.project_pane(workspace, tab, pane_id) else {
                        continue;
                    };
                    let terminal = pane.terminal;
                    let pane_status = pane.agent_status();
                    status_counts[usize::from(metadata::priority(pane_status))] += 1;
                    let agent = terminal.effective_agent_label();
                    let mut agent_index = None;
                    if terminal.agent_name.is_some() || agent.is_some() {
                        agent_index = Some(agents.len());
                        if pane_id == focused {
                            agent_row = Some(agents.len());
                        }
                        let presentation = terminal.effective_presentation();
                        if let Some(seq) = terminal.last_agent_completion_seq {
                            completions.insert(pane.pane_id.clone(), seq);
                        }
                        agents.push(protocol::ClientShellAgent {
                            pane_id: pane.pane_id.clone(),
                            workspace_id: workspace.id.clone(),
                            tab_id: info.tab_id.clone(),
                            name: terminal.agent_name.clone(),
                            display_agent: presentation.display_agent,
                            agent: agent.map(str::to_owned),
                            title: presentation.title,
                            terminal_title: terminal.terminal_title.clone(),
                            terminal_title_stripped: terminal.terminal_title_stripped(),
                            agent_status: pane.agent_status(),
                            state_change_seq: terminal.last_agent_state_change_seq.unwrap_or(0),
                            state_labels: sorted_pairs(presentation.state_labels),
                            tokens: sorted_pairs(terminal.metadata_tokens.values()),
                            focused: false,
                        });
                    }
                    if pane_id == focused {
                        pane_row = Some(panes.len());
                    }
                    let inputs_row = PaneInputs::new(
                        pane_id,
                        pane.number,
                        pane.pane,
                        terminal,
                        pane.runtime,
                        agent_index,
                        (tab_idx == 0 && pane_id == tab.root_pane)
                            .then(|| (identity_cwd.as_ref(), identity_foreground.take())),
                    );
                    let cwd = inputs_row.cwd.display().to_string();
                    let foreground_cwd = inputs_row
                        .foreground_cwd
                        .as_ref()
                        .map(|cwd| cwd.display().to_string());
                    inputs.push(inputs_row);
                    panes.push(protocol::ClientShellPane {
                        pane_id: pane.pane_id,
                        workspace_id: workspace.id.clone(),
                        tab_id: info.tab_id.clone(),
                        label: terminal.manual_label.clone(),
                        cwd: Some(cwd),
                        foreground_cwd,
                        focused: false,
                        right_click_passthrough: pane.pane.right_click_passthrough,
                    });
                }
                tab_rows.insert(info.tab_id.clone(), tabs.len());
                tabs.push(TabProjection {
                    workspace_idx,
                    tab_idx,
                    root_pane: tab.root_pane,
                    focused,
                    first_pane,
                    end_pane: panes.len(),
                    pane_id: pane_row.map(|row| panes[row].pane_id.clone()).or_else(|| {
                        workspace.public_pane_number(focused).map(|number| {
                            crate::workspace::public_pane_id_for_number(&workspace.id, number)
                        })
                    }),
                    pane_row,
                    agent_row,
                    follow_cwd: OnceLock::new(),
                    status_counts,
                });
                workspaces[workspace_idx].status_counts
                    [usize::from(metadata::priority(info.agent_status))] += 1;
                shell_tabs.push(protocol::ClientShellTab {
                    tab_id: info.tab_id,
                    workspace_id: info.workspace_id,
                    number: info.number,
                    label: info.label,
                    custom_label: !tab.is_auto_named(),
                    zoomed: tab.zoomed,
                    focused: false,
                    agent_status: info.agent_status,
                });
            }
        }

        let snapshot = protocol::ClientShellSnapshot {
            boot_id: boot_id.to_owned(),
            revision: 0,
            config_diagnostic: None,
            product_announcement: app.state.product_announcement.as_ref().map(|announcement| {
                protocol::ClientShellProductAnnouncement {
                    version: announcement.version.clone(),
                    id: announcement.id.clone(),
                    title: announcement.title.clone(),
                    body: announcement.body.clone(),
                    preview: announcement.preview,
                }
            }),
            update_available: app.state.update_available.clone(),
            update_install_command: app.state.update_install_command.clone(),
            server_keybindings_toml: app.client_shell_keybindings_profile().map(str::to_owned),
            latest_release_notes_available: app.state.latest_release_notes_available,
            integration_updates_available: app.state.integration_updates_available(),
            worktree_directory: app.state.worktree_directory.to_string_lossy().into_owned(),
            release_notes: app.state.latest_release_notes.as_ref().map(|notes| {
                protocol::ClientShellReleaseNotes {
                    version: notes.version.clone(),
                    body: notes.body.clone(),
                    preview: notes.preview,
                }
            }),
            focused_workspace_id: None,
            focused_tab_id: None,
            focused_pane_id: None,
            tab_bar_right: tab_bar_right(app, false),
            tab_bar_right_separator: app.state.tab_bar_right_separator.clone(),
            agent_view_label: app
                .state
                .agent_view_override
                .as_ref()
                .map(|view| view.label.clone().unwrap_or_else(|| "filtered".to_owned())),
            agent_order: crate::ui::agent_panel_entries_from(&app.state, &app.terminal_runtimes)
                .into_iter()
                .filter_map(|entry| app.public_pane_id(entry.ws_idx, entry.pane_id))
                .collect(),
            workspaces: shell_workspaces,
            tabs: shell_tabs,
            panes,
            agents,
            commands: app.client_shell_command_manifest(),
        };
        let rows = CachedRows::new(&snapshot);
        let pane_rows = tabs
            .iter()
            .enumerate()
            .flat_map(|(ti, tab)| {
                let inputs = &inputs;
                (tab.first_pane..tab.end_pane).map(move |pi| (inputs[pi].id(), (ti, pi)))
            })
            .collect();
        let priority_order = (app.state.agent_view_override.is_none()
            && app.state.agent_panel_sort == crate::app::state::AgentPanelSort::Priority)
            .then(|| inputs.iter().filter_map(PaneInputs::rank).collect());
        Self {
            snapshot,
            completions: EndpointAgentCompletions {
                boot_id: boot_id.to_owned(),
                revision: 0,
                completions,
            },
            workspaces,
            tabs,
            tab_rows,
            default_workspace: app
                .state
                .active
                .filter(|&index| index < app.state.workspaces.len()),
            fixed_launch_cwd,
            focused_tab_row: None,
            focused_pane_tab: None,
            zoomed: false,
            alternate_tab_bar_right: tab_bar_right(app, true),
            prepared_location: OnceLock::new(),
            inputs,
            pane_rows,
            rows,
            wires: Vec::new(),
            agent_view: app.state.agent_view_override.clone(),
            agent_panel_sort: app.state.agent_panel_sort,
            priority_order,
            priority_order_dirty: false,
        }
    }

    pub(super) fn prepare(
        &mut self,
        app: &app::App,
        revision: u64,
        config_diagnostic: Option<&str>,
        location: Option<&ClientShellLocation>,
    ) -> (&protocol::ClientShellSnapshot, &EndpointAgentCompletions) {
        self.snapshot.revision = revision;
        self.completions.revision = revision;
        if self.prepared_location.get().map(Option::as_ref) == Some(location)
            && self.snapshot.config_diagnostic.as_deref() == config_diagnostic
        {
            return (&self.snapshot, &self.completions);
        }
        if self.prepared_location.get().map(Option::as_ref) != Some(location) {
            self.prepared_location = OnceLock::from(location.cloned());
        }
        let default_tab = self
            .default_workspace
            .and_then(|index| self.workspaces[index].default_tab);
        let focused_workspace_id = location
            .and_then(|location| location.focused_workspace_id.as_deref())
            .or_else(|| {
                self.default_workspace
                    .map(|index| self.snapshot.workspaces[index].workspace_id.as_str())
            });
        let focused_tab_id = location
            .and_then(ClientShellLocation::focused_tab_id)
            .or_else(|| default_tab.map(|index| self.snapshot.tabs[index].tab_id.as_str()));
        let focused_tab_row = focused_tab_id.and_then(|id| self.tab_rows.get(id).copied());
        let resolved_tab = focused_tab_row.or_else(|| {
            let (workspace_idx, tab_idx) = app.parse_tab_id(focused_tab_id?)?;
            Some(self.workspaces[workspace_idx].first_tab + tab_idx)
        });
        let focused_pane_tab = resolved_tab
            .filter(|&index| self.tabs[index].pane_id.is_some())
            .or(default_tab);

        update_optional_text(&mut self.snapshot.config_diagnostic, config_diagnostic);
        update_optional_text(
            &mut self.snapshot.focused_workspace_id,
            focused_workspace_id,
        );
        update_optional_text(&mut self.snapshot.focused_tab_id, focused_tab_id);
        update_optional_text(
            &mut self.snapshot.focused_pane_id,
            focused_pane_tab.and_then(|index| self.tabs[index].pane_id.as_deref()),
        );

        if self.focused_tab_row != focused_tab_row {
            if let Some(index) = self.focused_tab_row {
                self.snapshot.tabs[index].focused = false;
                self.rows.tabs[index] = None;
            }
            if let Some(index) = focused_tab_row {
                self.snapshot.tabs[index].focused = true;
                self.rows.tabs[index] = None;
            }
            self.focused_tab_row = focused_tab_row;
        }
        if self.focused_pane_tab != focused_pane_tab {
            for (tab, focused) in [(self.focused_pane_tab, false), (focused_pane_tab, true)] {
                if let Some(tab) = tab.map(|index| &self.tabs[index]) {
                    if let Some(row) = tab.pane_row {
                        self.snapshot.panes[row].focused = focused;
                        self.rows.panes[row] = None;
                    }
                    if let Some(row) = tab.agent_row {
                        self.snapshot.agents[row].focused = focused;
                        self.rows.agents[row] = None;
                    }
                }
            }
            self.focused_pane_tab = focused_pane_tab;
        }

        let zoomed = resolved_tab.is_some_and(|index| self.snapshot.tabs[index].zoomed);
        if self.zoomed != zoomed {
            std::mem::swap(
                &mut self.snapshot.tab_bar_right,
                &mut self.alternate_tab_bar_right,
            );
            self.zoomed = zoomed;
        }

        let focused_workspace_id = self.snapshot.focused_workspace_id.as_deref();
        let panes = &self.snapshot.panes;
        for (workspace_idx, (workspace, metadata)) in self
            .snapshot
            .workspaces
            .iter_mut()
            .zip(&self.workspaces)
            .enumerate()
        {
            let client_tab =
                location.and_then(|location| location.active_tab_ids.get(&workspace.workspace_id));
            let active_tab_id = client_tab.map_or(metadata.default_tab_id.as_str(), String::as_str);
            let launch_cwd = self.fixed_launch_cwd.as_deref().unwrap_or_else(|| {
                let active_tab = match client_tab {
                    None => metadata.default_tab,
                    Some(tab_id) => self.tab_rows.get(tab_id).copied().or_else(|| {
                        let (workspace_idx, tab_idx) = app.parse_tab_id(tab_id)?;
                        Some(self.workspaces[workspace_idx].first_tab + tab_idx)
                    }),
                };
                active_tab
                    .map(|index| &self.tabs[index])
                    .filter(|tab| tab.workspace_idx == workspace_idx)
                    .and_then(|tab| {
                        tab.follow_cwd
                            .get_or_init(|| {
                                let pane_cwd =
                                    tab.pane_row.and_then(|row| panes[row].cwd.as_deref());
                                launch_cwd_from_tab(app, tab.workspace_idx, tab.tab_idx, pane_cwd)
                            })
                            .as_deref()
                    })
                    .unwrap_or(&metadata.identity_cwd)
            });
            let focused = focused_workspace_id == Some(workspace.workspace_id.as_str());
            if workspace.active_tab_id != active_tab_id
                || workspace.new_workspace_cwd != launch_cwd
                || workspace.focused != focused
            {
                update_text(&mut workspace.active_tab_id, active_tab_id);
                update_text(&mut workspace.new_workspace_cwd, launch_cwd);
                workspace.focused = focused;
                self.rows.workspaces[workspace_idx] = None;
            }
        }

        (&self.snapshot, &self.completions)
    }
}

fn sorted_pairs(values: HashMap<String, String>) -> Vec<(String, String)> {
    let mut pairs = values.into_iter().collect::<Vec<_>>();
    pairs.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    pairs
}

fn update_optional_text(field: &mut Option<String>, text: Option<&str>) {
    if let Some(text) = text {
        update_text(field.get_or_insert_with(String::new), text);
    } else {
        *field = None;
    }
}

fn update_text(field: &mut String, text: &str) {
    if field.as_str() != text {
        field.clear();
        field.push_str(text);
    }
}

fn launch_cwd_from_tab(
    app: &app::App,
    workspace_idx: usize,
    tab_idx: usize,
    pane_cwd: Option<&str>,
) -> Option<String> {
    let tab = &app.state.workspaces[workspace_idx].tabs[tab_idx];
    let terminal_id = tab.terminal_id(tab.layout.focused())?;
    if let Some(runtime) = app.terminal_runtimes.get(terminal_id) {
        // Follow uses a usable PTY group leader, not the more permissive
        // foreground_cwd exposed by pane metadata.
        #[cfg(not(unix))]
        if let Some(cwd) = pane_cwd {
            return Some(cwd.to_owned());
        }
        #[cfg(test)]
        metadata::CWD_PROBES.with(|count| count.set(count.get() + 1));
        if let Some(cwd) = runtime.follow_cwd() {
            return Some(cwd.display().to_string());
        }
    } else if pane_cwd.is_some() {
        return pane_cwd.map(str::to_owned);
    }
    app.state
        .terminals
        .get(terminal_id)
        .map(|terminal| terminal.cwd.display().to_string())
}

fn tab_bar_right(app: &app::App, zoomed: bool) -> Vec<protocol::ClientShellTabStatusSegment> {
    app.state
        .tab_bar_right
        .iter()
        .filter_map(|segment| match segment {
            crate::app::state::TabBarStatusSegment::Zoom if zoomed => {
                Some(protocol::ClientShellTabStatusSegment {
                    text: "ZOOM".to_owned(),
                    accent: true,
                })
            }
            crate::app::state::TabBarStatusSegment::Text(Some(text)) if !text.is_empty() => {
                Some(protocol::ClientShellTabStatusSegment {
                    text: text.clone(),
                    accent: false,
                })
            }
            crate::app::state::TabBarStatusSegment::Zoom
            | crate::app::state::TabBarStatusSegment::Text(_) => None,
        })
        .collect()
}

#[cfg(test)]
pub(super) struct RenderedPaneSurface {
    pub(super) frame: FrameData,
    pub(super) panes: Vec<protocol::PaneSurfacePane>,
    pub(super) splits: Vec<protocol::PaneSurfaceSplit>,
    pub(super) popup: Option<Box<protocol::ClientShellPopupSurface>>,
    pub(super) graphics: protocol::SurfaceGraphicsScene,
    pub(super) graphics_delivery: crate::kitty_graphics::surface::DeliveryCache,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum SurfaceRenderDeferred {
    Synchronized,
    Changed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct SurfaceRenderTarget {
    pub(super) target: Option<crate::ui::TabSurfaceTarget>,
    pub(super) area: Rect,
    pub(super) show_popup: bool,
    pub(super) cell_size: crate::kitty_graphics::HostCellSize,
}

#[derive(Clone)]
pub(crate) struct SurfaceCellCache {
    panes: Vec<PaneCellCache>,
    popup: Option<CellStamp>,
    chrome: Option<ChromeKey>,
}

pub(crate) struct ShiftedPaneStamp {
    pub(super) id: crate::layout::PaneId,
    pub(super) scroll: crate::pane::ScrollMetrics,
    pub(super) generation: u64,
}

impl SurfaceCellCache {
    pub(super) fn viewport_baseline(
        &self,
        id: crate::layout::PaneId,
        runtime: &TerminalRuntime,
        area: protocol::SurfaceRect,
        revision: u64,
        epoch: u64,
    ) -> Option<(u64, crate::pane::ScrollMetrics)> {
        let pane = self.panes.iter().find(|pane| pane.id == id)?;
        let stamp = &pane.stamp;
        (pane.isolated
            && protocol::SurfaceRect::from(stamp.area) == area
            && stamp.revision == revision
            && stamp.source.ptr_eq(&runtime.content_identity())
            && stamp.synchronized_epoch == epoch
            && !stamp.alternate_screen
            && stamp.kitty_placeholders == crate::kitty_graphics::is_enabled())
        .then_some((stamp.generation, stamp.scroll))
    }

    pub(super) fn invalidate_patch(
        &mut self,
        patch: &protocol::PaneSurfacePatch,
        shifted: &[ShiftedPaneStamp],
        frame_width: u16,
    ) {
        // Retained rows need not have the full renderer's link ordering or wide
        // cell normalization. Keep provenance only for untouched interiors.
        self.chrome = None;
        self.panes.retain_mut(|pane| {
            if let Some(next) = shifted.iter().find(|next| next.id == pane.id) {
                pane.stamp.scroll = next.scroll;
                pane.stamp.generation = next.generation;
                return true;
            }
            let inner = pane.stamp.area;
            !patch.rows.iter().any(|row| {
                let end = usize::from(row.x) + row.cells.len();
                let same_row = inner.y <= row.y && row.y < inner.bottom();
                if same_row && row.x < inner.right() && end > usize::from(inner.x) {
                    return true;
                }
                // A new wide neighbor can cover this interior's first cell,
                // including when it ends the previous physical row.
                let preceding = (same_row && end == usize::from(inner.x))
                    || (inner.x == 0
                        && end == usize::from(frame_width)
                        && row
                            .y
                            .checked_add(1)
                            .is_some_and(|y| inner.y <= y && y < inner.bottom()));
                preceding
                    && row.cells.last().is_some_and(|cell| {
                        super::render_stream::is_wide_symbol(cell.symbol.as_str())
                    })
            })
        });
    }
}

#[derive(Clone)]
struct PaneCellCache {
    id: crate::layout::PaneId,
    stamp: CellStamp,
    isolated: bool,
}

#[derive(Clone)]
struct CellStamp {
    source: Weak<AtomicU64>,
    revision: u64,
    generation: u64,
    area: Rect,
    synchronized_epoch: u64,
    scroll: crate::pane::ScrollMetrics,
    alternate_screen: bool,
    kitty_placeholders: bool,
}

impl CellStamp {
    fn sample(
        runtime: &TerminalRuntime,
        area: Rect,
        (epoch, revision): (u64, u64),
    ) -> Option<Self> {
        if !revision.is_multiple_of(2) || runtime.content_seq() != revision {
            return None;
        }
        let (generation, scroll) = runtime.clean_cell_stamp(area.height)?;
        let sample = Self {
            source: runtime.content_identity(),
            revision,
            generation,
            area,
            synchronized_epoch: epoch,
            scroll,
            alternate_screen: runtime.alternate_screen_active(),
            kitty_placeholders: crate::kitty_graphics::is_enabled(),
        };
        (runtime.content_seq() == revision && runtime.synchronized_output_state() == (false, epoch))
            .then_some(sample)
    }

    fn matches(&self, other: &Self) -> bool {
        self.source.ptr_eq(&other.source)
            && self.revision == other.revision
            && self.generation == other.generation
            && self.area == other.area
            && self.synchronized_epoch == other.synchronized_epoch
            && self.scroll == other.scroll
            && self.alternate_screen == other.alternate_screen
            && self.kitty_placeholders == other.kitty_placeholders
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ChromeKey {
    gaps: bool,
    borders: bool,
    colors: [ratatui::style::Color; 4],
    panes: Vec<PaneChrome>,
    splits: Vec<(ratatui::layout::Direction, u16, Rect)>,
}

#[derive(Clone, PartialEq, Eq)]
struct PaneChrome {
    id: crate::layout::PaneId,
    outer: Rect,
    inner: Rect,
    scrollbar: Option<Rect>,
    borders: ratatui::widgets::Borders,
    focused: bool,
    title: Option<String>,
}

impl ChromeKey {
    fn new(app: &app::App, layout: &crate::ui::TabSurfaceLayout) -> Option<Self> {
        let target = layout.target?;
        let state = &app.state;
        let ws = state.workspaces.get(target.workspace_index)?;
        let borders = state.pane_borders.draws_borders();
        let p = &state.palette;
        let panes = layout
            .pane_infos
            .iter()
            .map(|info| {
                // A missing runtime can draw a restore error in place of the terminal.
                state.runtime_for_pane_in_workspace(
                    &app.terminal_runtimes,
                    target.workspace_index,
                    info.id,
                )?;
                let title = (borders
                    && info.borders.contains(ratatui::widgets::Borders::TOP)
                    && info.rect.width > 4)
                    .then(|| {
                        ws.pane_state(info.id)
                            .and_then(|pane| state.terminals.get(&pane.attached_terminal_id))
                            .and_then(|terminal| {
                                terminal.border_label(state.show_agent_labels_on_pane_borders)
                            })
                    })
                    .flatten();
                Some(PaneChrome {
                    id: info.id,
                    outer: info.rect,
                    inner: info.inner_rect,
                    scrollbar: info.scrollbar_rect,
                    borders: info.borders,
                    focused: info.is_focused,
                    title,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            gaps: state.pane_gaps,
            borders,
            colors: [p.accent, p.overlay0, p.overlay1, p.surface_dim],
            panes,
            splits: layout
                .split_borders
                .iter()
                .map(|split| (split.direction, split.pos, split.area))
                .collect(),
        })
    }
}

pub(super) struct RenderedSurfaceText {
    frame: FrameData,
    pub(super) panes: Vec<protocol::PaneSurfacePane>,
    pub(super) splits: Vec<protocol::PaneSurfaceSplit>,
    popup: Option<Box<protocol::ClientShellPopupSurface>>,
    baseline: Option<Arc<protocol::PaneSurfaceFrame>>,
    frame_reused: bool,
    popup_reused: bool,
    pub(super) cells: Arc<SurfaceCellCache>,
    layout: crate::ui::TabSurfaceLayout,
    content_revisions: HashMap<crate::layout::PaneId, (u64, u64)>,
    popup_epoch: Option<u64>,
}

impl RenderedSurfaceText {
    pub(super) fn tab_cells_match(
        &self,
        last: &protocol::PaneSurfaceFrame,
        previous: Option<&SurfaceCellCache>,
    ) -> bool {
        let grid = self.frame_grid();
        if grid.width != last.frame.width || grid.height != last.frame.height {
            return false;
        }
        std::ptr::eq(grid, &last.frame)
            || (self.frame_reused
                && previous.is_some_and(|old| {
                    old.chrome == self.cells.chrome
                        && old.panes.len() == self.cells.panes.len()
                        && old
                            .panes
                            .iter()
                            .zip(&self.cells.panes)
                            .all(|(a, b)| a.id == b.id && a.stamp.matches(&b.stamp))
                }))
            || grid.cells == last.frame.cells
    }

    pub(super) fn frame_grid(&self) -> &FrameData {
        if self.frame_reused {
            &self.baseline.as_ref().expect("reused tab grid").frame
        } else {
            &self.frame
        }
    }

    pub(super) fn popup_grid(&self) -> Option<&FrameData> {
        if self.popup_reused {
            self.baseline
                .as_deref()?
                .popup
                .as_ref()
                .map(|popup| &popup.frame)
        } else {
            self.popup.as_ref().map(|popup| &popup.frame)
        }
    }

    pub(super) fn frame_header(&self) -> &FrameData {
        &self.frame
    }

    pub(super) fn popup_header(&self) -> Option<&protocol::ClientShellPopupSurface> {
        self.popup.as_deref()
    }

    pub(super) fn materialize_frame(&self) -> FrameData {
        let mut frame = self.frame_grid().clone();
        if self.frame_reused {
            frame.cursor.clone_from(&self.frame.cursor);
        }
        frame
    }

    pub(super) fn materialize_popup(&self) -> Option<Box<protocol::ClientShellPopupSurface>> {
        let mut popup = self.popup.clone()?;
        if self.popup_reused {
            popup.frame.clone_from(self.popup_grid()?);
        }
        Some(popup)
    }

    pub(super) fn take_frame(&mut self) -> FrameData {
        if self.frame_reused {
            self.materialize_frame()
        } else {
            std::mem::replace(&mut self.frame, grid_header(Rect::default(), None))
        }
    }

    pub(super) fn take_popup(&mut self) -> Option<Box<protocol::ClientShellPopupSurface>> {
        if self.popup_reused {
            self.materialize_popup()
        } else {
            self.popup.take()
        }
    }

    pub(super) fn graphics(
        &self,
        app: &app::App,
        cell_size: crate::kitty_graphics::HostCellSize,
        delivery: &crate::kitty_graphics::surface::DeliveryCache,
        client_id: u64,
    ) -> Result<
        (
            protocol::SurfaceGraphicsScene,
            crate::kitty_graphics::surface::DeliveryCache,
            crate::kitty_graphics::surface::SourceFiles,
        ),
        SurfaceRenderDeferred,
    > {
        let result = crate::server::client_shell_graphics::collect(
            app,
            &self.layout.pane_infos,
            &self.layout.split_borders,
            self.popup.as_deref(),
            self.layout.target,
            cell_size,
            delivery,
            client_id,
        );
        self.check_synchronization(app)?;
        Ok(result)
    }

    fn check_synchronization(&self, app: &app::App) -> Result<(), SurfaceRenderDeferred> {
        let check = |runtime: &TerminalRuntime, before| {
            let (synchronized, epoch) = runtime.synchronized_output_state();
            if synchronized {
                Err(SurfaceRenderDeferred::Synchronized)
            } else if epoch != before {
                Err(SurfaceRenderDeferred::Changed)
            } else {
                Ok(())
            }
        };
        if let Some(target) = self.layout.target {
            for (&id, &(epoch, _)) in &self.content_revisions {
                if let Some(runtime) = app.state.runtime_for_pane_in_workspace(
                    &app.terminal_runtimes,
                    target.workspace_index,
                    id,
                ) {
                    check(runtime, epoch)?;
                }
            }
        }
        if let Some(epoch) = self.popup_epoch {
            if let Some(runtime) = app
                .state
                .popup_pane
                .as_ref()
                .and_then(|popup| app.terminal_runtimes.get(&popup.terminal_id))
            {
                check(runtime, epoch)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn render_pane_surface(
    app: &mut app::App,
    target: Option<crate::ui::TabSurfaceTarget>,
    area: Rect,
    resize_panes: bool,
    show_popup: bool,
    cell_size: crate::kitty_graphics::HostCellSize,
    graphics_delivery: &crate::kitty_graphics::surface::DeliveryCache,
    client_id: u64,
) -> Result<RenderedPaneSurface, SurfaceRenderDeferred> {
    let text = render_surface_text(
        app,
        SurfaceRenderTarget {
            target,
            area,
            show_popup,
            cell_size,
        },
        resize_panes,
        None,
    )?;
    let (graphics, graphics_delivery, _) =
        text.graphics(app, cell_size, graphics_delivery, client_id)?;
    let frame = text.materialize_frame();
    let popup = text.materialize_popup();
    Ok(RenderedPaneSurface {
        frame,
        popup,
        panes: text.panes,
        splits: text.splits,
        graphics,
        graphics_delivery,
    })
}

#[cfg(test)]
thread_local! {
    pub(super) static SURFACE_TEXT_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn render_surface_text(
    app: &app::App,
    request: SurfaceRenderTarget,
    resize_panes: bool,
    baseline: Option<(&Arc<protocol::PaneSurfaceFrame>, &SurfaceCellCache)>,
) -> Result<RenderedSurfaceText, SurfaceRenderDeferred> {
    render_surface_text_impl(app, request, resize_panes, baseline, true)
}

fn render_surface_text_impl(
    app: &app::App,
    request: SurfaceRenderTarget,
    resize_panes: bool,
    baseline: Option<(&Arc<protocol::PaneSurfaceFrame>, &SurfaceCellCache)>,
    direct: bool,
) -> Result<RenderedSurfaceText, SurfaceRenderDeferred> {
    #[cfg(test)]
    SURFACE_TEXT_RENDERS.with(|count| count.set(count.get() + 1));
    let SurfaceRenderTarget {
        target,
        area,
        show_popup,
        cell_size,
    } = request;
    let layout = crate::ui::compute_tab_surface_for(
        &app.state,
        &app.terminal_runtimes,
        target,
        area,
        resize_panes,
        cell_size,
    );
    let mut content_revisions_before = HashMap::new();
    let mut reusable = HashMap::new();
    let baseline = baseline
        .filter(|(old, _)| old.frame.width == area.width && old.frame.height == area.height);
    if let Some(target) = target {
        for pane in &layout.pane_infos {
            if let Some(runtime) = app.state.runtime_for_pane_in_workspace(
                &app.terminal_runtimes,
                target.workspace_index,
                pane.id,
            ) {
                let (synchronized, epoch) = runtime.synchronized_output_state();
                if synchronized {
                    return Err(SurfaceRenderDeferred::Synchronized);
                }
                let revision = runtime.content_seq();
                let marker = (epoch, revision);
                content_revisions_before.insert(pane.id, marker);
                // Cursor exposure and reveal settings affect cursor metadata, not cells.
                if let Some((_, cache)) = baseline {
                    if let Some(previous) =
                        cache.panes.iter().find(|previous| previous.id == pane.id)
                    {
                        if CellStamp::sample(runtime, pane.inner_rect, marker)
                            .is_some_and(|current| previous.stamp.matches(&current))
                        {
                            reusable.insert(pane.id, previous);
                        }
                    }
                }
            }
        }
    }
    let popup_revision_before = if show_popup {
        app.state
            .popup_pane
            .as_ref()
            .and_then(|popup| app.terminal_runtimes.get(&popup.terminal_id))
            .map(|runtime| {
                let (synchronized, epoch) = runtime.synchronized_output_state();
                if synchronized {
                    return Err(SurfaceRenderDeferred::Synchronized);
                }
                Ok((epoch, runtime.content_seq()))
            })
            .transpose()?
    } else {
        None
    };
    let chrome = ChromeKey::new(app, &layout);
    let frame_reused = chrome.is_some()
        && reusable.len() == layout.pane_infos.len()
        && baseline.is_some_and(|(_, cache)| cache.chrome == chrome);
    let view = crate::ui::TabSurfaceView {
        target,
        pane_infos: &layout.pane_infos,
        split_borders: &layout.split_borders,
    };
    let cursor = crate::ui::tab_surface_cursor(&app.state, &app.terminal_runtimes, view);
    let mut isolated = HashMap::new();
    let frame = if frame_reused {
        grid_header(area, cursor)
    } else {
        reusable.retain(|_, pane| pane.isolated);
        let direct_frame = direct
            .then(|| {
                render_direct_tab_cells(
                    app,
                    view,
                    area,
                    cursor.clone(),
                    &content_revisions_before,
                    &mut isolated,
                )
            })
            .flatten();
        if let Some(frame) = direct_frame {
            // The direct compositor used raw local pane caches. Isolation must
            // be derived from the new neighbors, not the previous surface.
            reusable.clear();
            frame
        } else {
            render_tab_cells(
                app,
                view,
                area,
                cursor,
                baseline.map(|(surface, _)| &surface.frame),
                &mut reusable,
                &mut isolated,
            )
        }
    };
    let panes = target
        .map(|target| {
            let workspace_index = target.workspace_index;
            layout
                .pane_infos
                .iter()
                .filter_map(|pane| {
                    app.public_pane_id(workspace_index, pane.id).map(|pane_id| {
                        let runtime = app.state.runtime_for_pane_in_workspace(
                            &app.terminal_runtimes,
                            workspace_index,
                            pane.id,
                        );
                        let mouse_reporting =
                            runtime.is_some_and(|runtime| runtime.mouse_reporting_enabled());
                        let sgr_pixel_mouse =
                            runtime.is_some_and(|runtime| runtime.sgr_pixel_mouse_enabled());
                        let (pixel_width, pixel_height) = if cell_size.is_known() {
                            (
                                u32::from(pane.inner_rect.width) * cell_size.width_px,
                                u32::from(pane.inner_rect.height) * cell_size.height_px,
                            )
                        } else {
                            (0, 0)
                        };
                        let scroll =
                            runtime
                                .and_then(TerminalRuntime::scroll_metrics)
                                .map(|metrics| protocol::PaneSurfaceScrollMetrics {
                                    offset_from_bottom: metrics.offset_from_bottom as u64,
                                    max_offset_from_bottom: metrics.max_offset_from_bottom as u64,
                                    viewport_rows: metrics.viewport_rows as u64,
                                });
                        let content_revision = runtime.map_or(0, |runtime| {
                            let after = runtime.content_seq();
                            if content_revisions_before
                                .get(&pane.id)
                                .is_some_and(|&(_, before)| before == after)
                                && after.is_multiple_of(2)
                            {
                                after
                            } else {
                                after | 1
                            }
                        });
                        protocol::PaneSurfacePane {
                            pane_id,
                            content_revision,
                            rect: pane.rect.into(),
                            inner_rect: pane.inner_rect.into(),
                            scrollbar_rect: pane.scrollbar_rect.map(Into::into),
                            scroll,
                            focused: pane.is_focused,
                            mouse_reporting,
                            sgr_pixel_mouse,
                            alternate_screen_active: runtime
                                .is_some_and(|runtime| runtime.alternate_screen_active()),
                            pixel_width,
                            pixel_height,
                        }
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let pane_frames = layout
        .pane_infos
        .iter()
        .map(|pane| pane.rect)
        .collect::<Vec<_>>();
    let splits = layout
        .split_borders
        .iter()
        .filter_map(|split| {
            let hit_rect = split_hit_rect(
                split,
                app.state.pane_borders.draws_borders(),
                app.state.pane_gaps,
                &pane_frames,
            )?;
            let direction = match split.direction {
                ratatui::layout::Direction::Horizontal => {
                    protocol::PaneSurfaceSplitDirection::Horizontal
                }
                ratatui::layout::Direction::Vertical => {
                    protocol::PaneSurfaceSplitDirection::Vertical
                }
            };
            Some(protocol::PaneSurfaceSplit {
                direction,
                pos: split.pos,
                area: split.area.into(),
                hit_rect: hit_rect.into(),
                path: split.path.clone(),
            })
        })
        .collect();
    let mut pane_cells = Vec::new();
    if let Some(target) = target {
        for pane in &layout.pane_infos {
            let Some(&marker) = content_revisions_before.get(&pane.id) else {
                continue;
            };
            let runtime = app
                .state
                .runtime_for_pane_in_workspace(
                    &app.terminal_runtimes,
                    target.workspace_index,
                    pane.id,
                )
                .expect("visible runtime cannot change during synchronous rendering");
            let stamp = CellStamp::sample(runtime, pane.inner_rect, marker);
            let isolated = if let Some(previous) = reusable.get(&pane.id) {
                if !stamp
                    .as_ref()
                    .is_some_and(|stamp| previous.stamp.matches(stamp))
                {
                    return Err(SurfaceRenderDeferred::Changed);
                }
                previous.isolated
            } else {
                isolated.get(&pane.id).copied().unwrap_or(false)
            };
            if let Some(stamp) = stamp {
                pane_cells.push(PaneCellCache {
                    id: pane.id,
                    stamp,
                    isolated,
                });
            }
        }
    }
    let (popup, popup_stamp, popup_reused) = match popup_revision_before {
        Some(marker) => render_popup_surface(
            app,
            area,
            resize_panes,
            cell_size,
            marker,
            baseline.and_then(|(_, cache)| cache.popup.as_ref()),
        )?,
        None => (None, None, false),
    };
    let text = RenderedSurfaceText {
        frame,
        panes,
        splits,
        popup,
        baseline: baseline
            .filter(|_| frame_reused || popup_reused)
            .map(|(surface, _)| Arc::clone(surface)),
        frame_reused,
        popup_reused,
        cells: Arc::new(SurfaceCellCache {
            panes: pane_cells,
            chrome,
            popup: popup_stamp,
        }),
        layout,
        content_revisions: content_revisions_before,
        popup_epoch: popup_revision_before.map(|(epoch, _)| epoch),
    };
    text.check_synchronization(app)?;
    Ok(text)
}

fn grid_header(area: Rect, cursor: Option<protocol::CursorState>) -> FrameData {
    FrameData {
        cells: Vec::new(),
        width: area.width,
        height: area.height,
        cursor,
        hyperlinks: Vec::new(),
        graphics: Vec::new(),
    }
}

fn render_direct_tab_cells(
    app: &app::App,
    view: crate::ui::TabSurfaceView<'_>,
    area: Rect,
    cursor: Option<protocol::CursorState>,
    markers: &HashMap<crate::layout::PaneId, (u64, u64)>,
    isolated: &mut HashMap<crate::layout::PaneId, bool>,
) -> Option<FrameData> {
    use crate::server::render_stream::is_wide_symbol;

    // Chrome must not overlap a cell written by a terminal or another pane.
    // The ordinary compositor remains authoritative for those layouts.
    let workspace = view.target?.workspace_index;
    if area.x != 0
        || area.y != 0
        || markers.len() != view.pane_infos.len()
        || view.pane_infos.iter().any(|pane| {
            let inner = pane.inner_rect;
            inner.is_empty()
                || area.intersection(inner) != inner
                || view
                    .pane_infos
                    .iter()
                    .any(|other| other.id != pane.id && inner.intersects(other.rect))
        })
    {
        return None;
    }
    let chrome = crate::ui::tab_surface_chrome(&app.state, &app.terminal_runtimes, view, area);
    if chrome.iter().any(|&((y, x), _)| {
        x >= area.width
            || y >= area.height
            || view.pane_infos.iter().any(|pane| {
                let rect = pane.inner_rect;
                x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
            })
    }) {
        return None;
    }
    let mut chrome = chrome.into_iter().peekable();

    let mut panes = Vec::with_capacity(view.pane_infos.len());
    for pane in view.pane_infos {
        let runtime =
            app.state
                .runtime_for_pane_in_workspace(&app.terminal_runtimes, workspace, pane.id)?;
        let cells = runtime.render_surface_cells(pane.inner_rect, *markers.get(&pane.id)?)?;
        panes.push((pane, cells));
    }
    panes.sort_unstable_by_key(|(pane, _)| pane.inner_rect.x);

    let mut frame = grid_header(area, cursor);
    frame
        .cells
        .reserve_exact(usize::from(area.width) * usize::from(area.height));
    let blank = protocol::CellData::from_ratatui_cell(&ratatui::buffer::Cell::EMPTY);
    let mut grid = DirectGrid {
        frame,
        link_indices: HashMap::new(),
        blank,
        covered: false,
        emoji_spacer: false,
    };
    for y in 0..area.height {
        let mut x = 0;
        for (pane, rendered) in panes
            .iter()
            .filter(|(pane, _)| y >= pane.inner_rect.y && y < pane.inner_rect.bottom())
        {
            let inner = pane.inner_rect;
            grid.append_chrome(&mut chrome, y, x..inner.x);
            let pane_width = usize::from(inner.width);
            let start = usize::from(y - inner.y) * pane_width;
            let row = &rendered.cells[start..start + pane_width];
            if grid.covered
                || (rendered.has_wide
                    && row
                        .last()
                        .is_some_and(|cell| is_wide_symbol(cell.symbol.as_str())))
            {
                isolated.insert(pane.id, false);
            }
            if !rendered.has_wide && rendered.links.is_empty() && !grid.covered {
                grid.frame.cells.extend_from_slice(row);
            } else {
                let mut next_link = rendered.links.partition_point(|(pos, _, _)| pos.1 < y);
                for (x, cell) in (inner.x..inner.right()).zip(row) {
                    let link = rendered
                        .links
                        .get(next_link)
                        .and_then(|(pos, symbol, uri)| {
                            (*pos == (x, y)).then_some((symbol.as_str(), uri.as_str()))
                        });
                    next_link += usize::from(link.is_some());
                    grid.append(cell, link);
                }
            }
            x = inner.right();
        }
        grid.append_chrome(&mut chrome, y, x..area.width);
    }
    for (pane, _) in &panes {
        isolated.entry(pane.id).or_insert(true);
    }
    Some(grid.frame)
}

struct DirectGrid<'a> {
    frame: FrameData,
    link_indices: HashMap<&'a str, u32>,
    blank: protocol::CellData,
    covered: bool,
    emoji_spacer: bool,
}

impl<'a> DirectGrid<'a> {
    fn append_chrome(
        &mut self,
        chrome: &mut std::iter::Peekable<impl Iterator<Item = ((u16, u16), protocol::CellData)>>,
        y: u16,
        columns: std::ops::Range<u16>,
    ) {
        let mut x = columns.start;
        while let Some(((_, col), cell)) =
            chrome.next_if(|&((row, col), _)| row == y && col < columns.end)
        {
            self.append_blank(usize::from(col - x));
            self.append(&cell, None);
            x = col + 1;
        }
        self.append_blank(usize::from(columns.end - x));
    }

    fn append_blank(&mut self, count: usize) {
        if count != 0 {
            self.frame
                .cells
                .resize(self.frame.cells.len() + count, self.blank.clone());
            self.covered = false;
            self.emoji_spacer = false;
        }
    }

    fn append(&mut self, raw: &protocol::CellData, link: Option<(&str, &'a str)>) {
        // Preserve the presentation rules of drop_unpresented_cells, including
        // a wide symbol covering the first cell of the next physical row.
        let symbol = raw.symbol.as_str();
        let wide = crate::server::render_stream::is_wide_symbol(symbol);
        let presented = !raw.skip && !self.covered;
        let cell = if raw.skip || (self.covered && !self.emoji_spacer) {
            &self.blank
        } else {
            raw
        };
        self.covered = wide;
        self.emoji_spacer = presented && wide && symbol.contains('\u{fe0f}');
        let uri = link.and_then(|(symbol, uri)| (symbol == cell.symbol.as_str()).then_some(uri));
        push_linked_cell(&mut self.frame, &mut self.link_indices, cell.clone(), uri);
    }
}

fn render_tab_cells(
    app: &app::App,
    view: crate::ui::TabSurfaceView<'_>,
    area: Rect,
    cursor: Option<protocol::CursorState>,
    previous: Option<&FrameData>,
    reusable: &mut HashMap<crate::layout::PaneId, &PaneCellCache>,
    isolated: &mut HashMap<crate::layout::PaneId, bool>,
) -> FrameData {
    use crate::server::render_stream::{draw_to_buffer, drop_unpresented_cells};

    let draw = |reusable: &HashMap<_, _>| {
        let links = if reusable.is_empty() {
            crate::ui::tab_surface_hyperlinks(&app.state, &app.terminal_runtimes, view)
        } else {
            let mut links = Vec::new();
            if let Some(target) = view.target {
                for pane in view.pane_infos {
                    if !reusable.contains_key(&pane.id) {
                        if let Some(runtime) = app.state.runtime_for_pane_in_workspace(
                            &app.terminal_runtimes,
                            target.workspace_index,
                            pane.id,
                        ) {
                            links.extend(runtime.visible_hyperlinks(pane.inner_rect));
                        }
                    }
                }
            }
            links
        };
        let buffer = draw_to_buffer(area, |frame| {
            crate::ui::render_tab_surface(&app.state, &app.terminal_runtimes, view, frame, |id| {
                reusable.contains_key(&id)
            });
        });
        (buffer, links)
    };

    // A normalized cell can depend on the previous raw cell, even across a row
    // boundary. Only splice isolated interiors, and reject a new wide neighbor.
    reusable.retain(|_, pane| {
        let inner = pane.stamp.area;
        inner.width != 0
            && inner.height != 0
            && view
                .pane_infos
                .iter()
                .all(|other| other.id == pane.id || !inner.intersects(other.rect))
    });
    let (mut buffer, mut links) = draw(reusable);
    if reusable.values().any(|pane| {
        !isolated_rows(&buffer, pane.stamp.area)
            || interior_rows(area.width, pane.stamp.area).any(|row| {
                buffer.content[row]
                    .iter()
                    .any(|cell| cell != &ratatui::buffer::Cell::EMPTY)
            })
    }) {
        reusable.clear();
        (buffer, links) = draw(reusable);
    }
    for pane in view.pane_infos {
        if !reusable.contains_key(&pane.id) {
            isolated.insert(
                pane.id,
                isolated_rows(&buffer, pane.inner_rect)
                    && view.pane_infos.iter().all(|other| {
                        other.id == pane.id || !pane.inner_rect.intersects(other.rect)
                    }),
            );
        }
    }

    drop_unpresented_cells(&mut buffer);
    if reusable.is_empty() {
        return FrameData::from_ratatui_buffer_with_hyperlinks(&buffer, cursor, &links);
    }
    let previous = previous.expect("retained pane cells require a baseline");
    let mut interiors = reusable
        .values()
        .map(|pane| pane.stamp.area)
        .collect::<Vec<_>>();
    interiors.sort_unstable_by_key(|rect| rect.x);
    stitch_tab_cells(&buffer, cursor, &links, previous, &interiors)
}

fn interior_rows(width: u16, inner: Rect) -> impl Iterator<Item = std::ops::Range<usize>> {
    (inner.y..inner.bottom()).map(move |y| {
        let start = usize::from(y) * usize::from(width) + usize::from(inner.x);
        start..start + usize::from(inner.width)
    })
}

fn isolated_rows(buffer: &ratatui::buffer::Buffer, inner: Rect) -> bool {
    use crate::server::render_stream::is_wide_symbol;

    if inner.width == 0 || inner.height == 0 {
        return false;
    }
    interior_rows(buffer.area.width, inner).all(|row| {
        let wide_at = |i: usize| is_wide_symbol(buffer.content[i].symbol());
        (row.start == 0 || !wide_at(row.start - 1)) && !wide_at(row.end - 1)
    })
}

fn push_linked_cell<'a>(
    frame: &mut FrameData,
    indices: &mut HashMap<&'a str, u32>,
    mut cell: protocol::CellData,
    uri: Option<&'a str>,
) {
    cell.hyperlink = uri.map(|uri| {
        *indices.entry(uri).or_insert_with(|| {
            let index = frame.hyperlinks.len() as u32;
            frame.hyperlinks.push(uri.to_owned());
            index
        })
    });
    frame.cells.push(cell);
}

fn stitch_tab_cells(
    buffer: &ratatui::buffer::Buffer,
    cursor: Option<protocol::CursorState>,
    links: &[((u16, u16), String, String)],
    previous: &FrameData,
    interiors: &[Rect],
) -> FrameData {
    let mut frame = grid_header(buffer.area, cursor);
    frame.cells.reserve_exact(buffer.content.len());
    let links = links
        .iter()
        .map(|(pos, symbol, uri)| (*pos, (symbol.as_str(), uri.as_str())))
        .collect::<HashMap<_, _>>();
    let mut indices = HashMap::new();
    let width = usize::from(buffer.area.width);
    // Both grids use local link indices. Intern again in screen order, as
    // FrameData's full conversion does, including links spanning panes.
    for y in 0..buffer.area.height {
        let base = usize::from(y) * width;
        let mut x = 0;
        for inner in interiors
            .iter()
            .filter(|inner| y >= inner.y && y < inner.bottom())
            .map(Some)
            .chain(std::iter::once(None))
        {
            for col in x..inner.map_or(buffer.area.width, |inner| inner.x) {
                let cell = &buffer.content[base + usize::from(col)];
                let uri = links
                    .get(&(col, y))
                    .and_then(|&(symbol, uri)| (symbol == cell.symbol()).then_some(uri));
                push_linked_cell(
                    &mut frame,
                    &mut indices,
                    protocol::CellData::from_ratatui_cell(cell),
                    uri,
                );
            }
            if let Some(inner) = inner {
                for cell in
                    &previous.cells[base + usize::from(inner.x)..base + usize::from(inner.right())]
                {
                    let uri = cell
                        .hyperlink
                        .and_then(|index| previous.hyperlinks.get(index as usize))
                        .map(String::as_str);
                    push_linked_cell(&mut frame, &mut indices, cell.clone(), uri);
                }
                x = inner.right();
            }
        }
    }
    frame
}

type PopupText = (
    Option<Box<protocol::ClientShellPopupSurface>>,
    Option<CellStamp>,
    bool,
);

fn render_popup_surface(
    app: &app::App,
    area: Rect,
    resize_runtime: bool,
    cell_size: crate::kitty_graphics::HostCellSize,
    mut marker: (u64, u64),
    previous: Option<&CellStamp>,
) -> Result<PopupText, SurfaceRenderDeferred> {
    let popup = app
        .state
        .popup_pane
        .as_ref()
        .expect("popup recorded before draw");
    let geometry = if resize_runtime {
        resize_popup_runtime(app, area, cell_size)
    } else {
        crate::popup_size::resolve_popup_geometry(popup.width, popup.height, area)
    };
    let Some(geometry) = geometry else {
        return Ok((None, None, false));
    };
    let runtime = app
        .terminal_runtimes
        .get(&popup.terminal_id)
        .expect("popup runtime recorded");
    if resize_runtime {
        marker.1 = runtime.content_seq();
    }
    let content_area = Rect::new(0, 0, geometry.inner.width, geometry.inner.height);
    let reused = previous.is_some_and(|previous| {
        CellStamp::sample(runtime, content_area, marker).is_some_and(|now| previous.matches(&now))
    });
    let frame = if reused {
        grid_header(content_area, None)
    } else {
        let (buffer, cursor) =
            crate::server::render_stream::render_terminal_virtual(runtime, content_area);
        let hyperlinks = runtime.visible_hyperlinks(content_area);
        FrameData::from_ratatui_buffer_with_hyperlinks(&buffer, cursor, &hyperlinks)
    };
    let stamp = CellStamp::sample(runtime, content_area, marker);
    if reused
        && !previous
            .zip(stamp.as_ref())
            .is_some_and(|(old, now)| old.matches(now))
    {
        return Err(SurfaceRenderDeferred::Changed);
    }
    let title = app
        .state
        .terminals
        .get(&popup.terminal_id)
        .and_then(|terminal| terminal.manual_label.clone())
        .unwrap_or_else(|| "popup".to_owned());
    let (pixel_width, pixel_height) = if cell_size.is_known() {
        (
            u32::from(content_area.width) * cell_size.width_px,
            u32::from(content_area.height) * cell_size.height_px,
        )
    } else {
        (0, 0)
    };
    Ok((
        Some(Box::new(protocol::ClientShellPopupSurface {
            terminal_id: popup.terminal_id.to_string(),
            title,
            width: popup.width.map(client_popup_size),
            height: popup.height.map(client_popup_size),
            frame,
            mouse_reporting: runtime.mouse_reporting_enabled(),
            sgr_pixel_mouse: runtime.sgr_pixel_mouse_enabled(),
            pixel_width,
            pixel_height,
        })),
        stamp,
        reused,
    ))
}

pub(super) fn resize_popup_runtime(
    app: &app::App,
    area: Rect,
    cell_size: crate::kitty_graphics::HostCellSize,
) -> Option<crate::popup_size::PopupResolvedGeometry> {
    let popup = app.state.popup_pane.as_ref()?;
    let geometry = crate::popup_size::resolve_popup_geometry(popup.width, popup.height, area)?;
    let runtime = app.terminal_runtimes.get(&popup.terminal_id)?;
    if !app
        .state
        .direct_attach_resize_locks
        .contains(&popup.terminal_id)
    {
        runtime.resize(
            geometry.inner.height,
            geometry.inner.width,
            cell_size.width_px,
            cell_size.height_px,
        );
    }
    Some(geometry)
}

fn client_popup_size(size: crate::popup_size::PopupSize) -> protocol::ClientShellPopupSize {
    match size {
        crate::popup_size::PopupSize::Cells(cells) => protocol::ClientShellPopupSize::Cells(cells),
        crate::popup_size::PopupSize::Percent(percent) => {
            protocol::ClientShellPopupSize::Percent(percent)
        }
    }
}

fn split_hit_rect(
    split: &crate::layout::SplitBorder,
    pane_borders: bool,
    pane_gaps: bool,
    pane_frames: &[Rect],
) -> Option<Rect> {
    let hit = match (split.direction, pane_borders, pane_gaps) {
        (ratatui::layout::Direction::Horizontal, true, false) => {
            Rect::new(split.pos, split.area.y, 1, split.area.height)
        }
        (ratatui::layout::Direction::Horizontal, true, true) => {
            let start = split.pos.saturating_sub(1);
            Rect::new(
                start,
                split.area.y,
                split.pos.saturating_sub(start).saturating_add(1),
                split.area.height,
            )
        }
        (ratatui::layout::Direction::Horizontal, false, true) => Rect::new(
            split.pos.checked_sub(1)?,
            split.area.y,
            1,
            split.area.height,
        ),
        (ratatui::layout::Direction::Vertical, true, false) => {
            Rect::new(split.area.x, split.pos, split.area.width, 1)
        }
        (ratatui::layout::Direction::Vertical, true, true) => {
            let start = split.pos.saturating_sub(1);
            Rect::new(
                split.area.x,
                start,
                split.area.width,
                split.pos.saturating_sub(start).saturating_add(1),
            )
        }
        (ratatui::layout::Direction::Vertical, false, true) => {
            Rect::new(split.area.x, split.pos.checked_sub(1)?, split.area.width, 1)
        }
        (_, false, false) => return None,
    };
    if !pane_borders
        && pane_frames.iter().any(|pane| {
            hit.x < pane.right()
                && hit.right() > pane.x
                && hit.y < pane.bottom()
                && hit.bottom() > pane.y
        })
    {
        return None;
    }
    Some(hit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn sparse_chrome_directly_composes_split_and_zoom_like_full_render() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = app::App::new(
            &crate::config::Config::default(),
            app::AppPolicy::TEST,
            None,
            rx,
            crate::api::EventHub::default(),
        );
        let mut ws = crate::workspace::Workspace::test_new("chrome");
        let left = ws.tabs[0].root_pane;
        let right = ws.test_split(ratatui::layout::Direction::Horizontal);
        let mut history = "history\r\n".repeat(22);
        history.push_str("\x1b]8;;https://example.com\x1b\\界️x\x1b]8;;\x1b\\");
        ws.insert_test_runtime(
            left,
            TerminalRuntime::test_with_scrollback_bytes(38, 10, 10_000, history.as_bytes()),
        );
        ws.insert_test_runtime(
            right,
            TerminalRuntime::test_with_screen_bytes(38, 10, "\x1b[10;37H界".as_bytes()),
        );
        app.state.workspaces.push(ws);
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        app.state.pane_borders = crate::config::PaneBordersConfig::Always;
        app.state.pane_scrollbars = true;
        for pane in [left, right] {
            let id = app.state.workspaces[0].terminal_id(pane).unwrap().clone();
            app.state.terminals.get_mut(&id).unwrap().manual_label = Some("pane 界 👩‍💻".into());
        }
        let area = Rect::new(0, 0, 80, 12);
        let target = Some(crate::ui::TabSurfaceTarget {
            workspace_index: 0,
            tab_index: 0,
        });
        for (gaps, zoomed) in [(false, false), (true, false), (false, true)] {
            app.state.pane_gaps = gaps;
            let ws = &mut app.state.workspaces[0];
            ws.tabs[0].zoomed = zoomed;
            ws.tabs[0].layout.focus_pane(left);
            let request = SurfaceRenderTarget {
                target,
                area,
                show_popup: false,
                cell_size: Default::default(),
            };
            let full = render_surface_text_impl(&app, request, true, None, false).unwrap();
            let view = crate::ui::TabSurfaceView {
                target,
                pane_infos: &full.layout.pane_infos,
                split_borders: &full.layout.split_borders,
            };
            let cursor = full.frame_header().cursor.clone();
            let direct = render_direct_tab_cells(
                &app,
                view,
                area,
                cursor,
                &full.content_revisions,
                &mut HashMap::new(),
            )
            .expect("ordinary split and zoom layouts should not use the scratch buffer");
            assert_eq!(direct, *full.frame_grid());
            assert!(!direct.hyperlinks.is_empty());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn revisited_tab_reuses_cells_without_reading_the_terminal() {
        use crate::pane::RENDER_CELL_READS;

        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = app::App::new(
            &crate::config::Config::default(),
            app::AppPolicy::TEST,
            None,
            rx,
            crate::api::EventHub::default(),
        );
        let mut workspace = crate::workspace::Workspace::test_new("surf");
        let second = workspace.test_add_tab(None);
        for (tab, text) in [
            (
                0,
                "\x1b[31mfirst\u{301}\x1b[0m \x1b]8;id=a;https://a.test\x1b\\界\x1b]8;;\x1b\\",
            ),
            (second, "second"),
        ] {
            workspace.insert_test_runtime(
                workspace.tabs[tab].root_pane,
                TerminalRuntime::test_with_screen_bytes(47, 13, text.as_bytes()),
            );
        }
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();

        let request = |tab_index| SurfaceRenderTarget {
            target: Some(crate::ui::TabSurfaceTarget {
                workspace_index: 0,
                tab_index,
            }),
            area: Rect::new(0, 0, 48, 13),
            show_popup: false,
            cell_size: Default::default(),
        };
        RENDER_CELL_READS.set(0);
        let first = render_surface_text(&app, request(0), false, None).unwrap();
        assert!(RENDER_CELL_READS.get() > 0);
        let other = render_surface_text(&app, request(second), false, None).unwrap();
        let other_frame = Arc::new(protocol::PaneSurfaceFrame {
            boot_id: "boot".into(),
            projection_revision: 1,
            surface_revision: 1,
            frame: other.materialize_frame(),
            panes: other.panes,
            splits: other.splits,
            popup: None,
            graphics: Default::default(),
        });

        RENDER_CELL_READS.set(0);
        let revisit = render_surface_text(
            &app,
            request(0),
            false,
            Some((&other_frame, other.cells.as_ref())),
        )
        .unwrap();
        assert_eq!(RENDER_CELL_READS.get(), 0);
        assert_eq!(revisit.frame_grid(), first.frame_grid());
        let scratch = render_surface_text_impl(&app, request(0), false, None, false).unwrap();
        assert_eq!(revisit.frame_grid(), scratch.frame_grid());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn reused_pane_and_popup_cells_match_scripted_scratch_rendering() {
        use crate::pane::RENDER_CELL_READS;

        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = app::App::new(
            &crate::config::Config::default(),
            app::AppPolicy::TEST,
            None,
            rx,
            crate::api::EventHub::default(),
        );
        let mut workspace = crate::workspace::Workspace::test_new("surface");
        let left = workspace.focused_pane_id().unwrap();
        let right = workspace.test_split(ratatui::layout::Direction::Horizontal);
        let history = (0..25)
            .map(|n| format!("history {n}\r\n"))
            .collect::<String>();
        workspace.insert_test_runtime(
            left,
            TerminalRuntime::test_with_scrollback_bytes(40, 12, 1000, history.as_bytes()),
        );
        workspace.insert_test_runtime(
            right,
            TerminalRuntime::test_with_screen_bytes(
                40,
                12,
                "\x1b]8;;https://right.example\x1b\\界 right\x1b]8;;\x1b\\".as_bytes(),
            ),
        );
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();

        let mut request = SurfaceRenderTarget {
            target: Some(crate::ui::TabSurfaceTarget {
                workspace_index: 0,
                tab_index: 0,
            }),
            area: Rect::new(0, 0, 80, 12),
            show_popup: true,
            cell_size: crate::kitty_graphics::HostCellSize::default(),
        };
        let mut primary = None;
        let mut observer = None;
        fn runtime(app: &app::App, id: crate::layout::PaneId) -> &TerminalRuntime {
            &app.state.workspaces[0].test_runtimes[&id]
        }

        let compare =
            |app: &app::App,
             request,
             resize,
             baseline: &mut Option<(Arc<_>, Arc<SurfaceCellCache>)>| {
                RENDER_CELL_READS.set(0);
                let text = render_surface_text(
                    app,
                    request,
                    resize,
                    baseline
                        .as_ref()
                        .map(|(frame, cache)| (frame, cache.as_ref())),
                )
                .unwrap();
                let reads = RENDER_CELL_READS.replace(0);
                let scratch = render_surface_text_impl(app, request, false, None, false).unwrap();
                let retained = protocol::PaneSurfaceFrame {
                    boot_id: "boot".into(),
                    projection_revision: 1,
                    surface_revision: 1,
                    frame: text.materialize_frame(),
                    popup: text.materialize_popup(),
                    panes: text.panes,
                    splits: text.splits,
                    graphics: Default::default(),
                };
                assert_eq!(retained.frame, scratch.materialize_frame());
                assert_eq!(retained.popup, scratch.materialize_popup());
                assert_eq!(retained.panes, scratch.panes);
                assert_eq!(retained.splits, scratch.splits);
                *baseline = Some((Arc::new(retained), text.cells));
                (reads, RENDER_CELL_READS.get())
            };

        compare(&app, request, true, &mut primary);
        let _ = runtime(&app, left).test_process_pty_bytes(
            "\x1b]8;;https://left.example\x1b\\語 left\x1b]8;;\x1b\\".as_bytes(),
        );
        let (reads, full) = compare(&app, request, false, &mut primary);
        assert!(reads < full, "unchanged split was read from the VT");

        runtime(&app, left).scroll_up(3);
        compare(&app, request, false, &mut primary);
        runtime(&app, left).scroll_reset();
        request.area = Rect::new(0, 0, 74, 14);
        compare(&app, request, true, &mut primary);
        let other = SurfaceRenderTarget {
            area: Rect::new(0, 0, 70, 12),
            ..request
        };
        compare(&app, other, false, &mut observer);

        runtime(&app, left).apply_host_terminal_theme(crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 21,
                g: 52,
                b: 83,
            }),
            ..Default::default()
        });
        app.state.workspaces[0].tabs[0].layout.focus_pane(left);
        compare(&app, request, false, &mut primary);
        compare(&app, other, false, &mut observer);

        let (_, popup) = app
            .install_test_popup_runtime(TerminalRuntime::test_with_screen_bytes(20, 4, b"popup"));
        compare(&app, request, true, &mut primary);
        let _ = app
            .terminal_runtimes
            .get(&popup)
            .unwrap()
            .test_process_pty_bytes(b"\rtyped");
        let (reads, full) = compare(&app, request, false, &mut primary);
        assert!(
            reads > 0 && reads < full,
            "typing should read only the popup"
        );
        app.state.popup_pane = None;
        compare(&app, request, false, &mut primary);

        let _ = runtime(&app, left).test_process_pty_bytes(b"\x1b[?1049h\x1b[?25lALT");
        compare(&app, request, true, &mut primary);
        compare(&app, other, false, &mut observer);
        let _ = runtime(&app, left).test_process_pty_bytes(b"\x1b[?1049l\x1b[?25h");
        compare(&app, request, true, &mut primary);
        compare(&app, other, false, &mut observer);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_metadata_skips_scroll_reads_and_preserves_public_session_data() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = crate::app::App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let mut workspace = crate::workspace::Workspace::test_new("active");
        workspace.test_add_tab(None);
        app.state.workspaces = vec![workspace, crate::workspace::Workspace::test_new("hidden")];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        let history = (0..40)
            .map(|line| format!("line-{line}\r\n"))
            .collect::<String>();
        for (index, terminal) in app.state.terminals.values_mut().enumerate() {
            if index < 2 {
                terminal.set_detected_state(
                    Some(crate::detect::Agent::Pi),
                    crate::detect::AgentState::Working,
                );
                terminal.agent_name = Some(format!("agent-{index}"));
                terminal.last_agent_state_change_seq = Some(5);
                terminal.last_agent_completion_seq = Some(7);
            }
            let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                20,
                5,
                1000,
                history.as_bytes(),
            );
            runtime.scroll_up(3);
            app.terminal_runtimes.insert(terminal.id.clone(), runtime);
        }

        let (shell, completions) = snapshot_with_completions(&app, "boot", 9, None, None);
        let metadata = app.session_metadata_snapshot();
        assert_eq!(metadata.panes.len(), 3);
        assert_eq!(metadata.agents.len(), 2);
        assert!(metadata.panes.iter().all(|pane| pane.scroll.is_none()));
        assert!(app
            .terminal_runtimes
            .values()
            .all(|runtime| runtime.test_scroll_metrics_reads() == 0));

        let mut public = app.session_snapshot();
        assert_eq!(public.layouts.len(), 3);
        for pane in &mut public.panes {
            let scroll = pane
                .scroll
                .take()
                .expect("public session must expose scroll");
            assert_eq!(scroll.offset_from_bottom, 3);
            assert!(scroll.max_offset_from_bottom >= 3);
            assert_eq!(scroll.viewport_rows, 5);
        }
        assert_eq!(metadata, public);
        assert!(app
            .terminal_runtimes
            .values()
            .all(|runtime| runtime.test_scroll_metrics_reads() == 1));

        assert_eq!(shell.panes.len(), 3);
        assert_eq!(shell.agents.len(), 2);
        assert_eq!(shell.focused_pane_id, metadata.focused_pane_id);
        for (pane, public_pane) in shell.panes.iter().zip(&metadata.panes) {
            assert_eq!(pane.pane_id, public_pane.pane_id);
            assert_eq!(pane.workspace_id, public_pane.workspace_id);
            assert_eq!(pane.tab_id, public_pane.tab_id);
            assert_eq!(pane.cwd, public_pane.cwd);
        }
        for (agent, public_agent) in shell.agents.iter().zip(&metadata.agents) {
            assert_eq!(agent.pane_id, public_agent.pane_id);
            assert_eq!(agent.name, public_agent.name);
            assert_eq!(agent.agent_status, public_agent.agent_status);
            assert_eq!(agent.state_change_seq, 5);
        }
        assert_eq!(completions.revision, 9);
        assert_eq!(completions.completions.len(), 2);
        assert!(completions.completions.iter().all(|(_, seq)| *seq == 7));
        assert!(app
            .terminal_runtimes
            .values()
            .all(|runtime| runtime.test_scroll_metrics_reads() == 1));
    }

    #[tokio::test]
    async fn one_status_mutation_visits_one_of_two_hundred_panes_without_cwd_probes() {
        use crate::detect::{Agent, AgentState};
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = app::App::new(
            &crate::config::Config::default(),
            app::AppPolicy::TEST,
            None,
            rx,
            crate::api::EventHub::default(),
        );
        let mut workspace = crate::workspace::Workspace::test_new("status");
        let root = workspace.tabs[0].root_pane;
        for _ in 1..200 {
            workspace.test_split(ratatui::layout::Direction::Horizontal);
        }
        app.state.workspaces.push(workspace);
        app.state.active = Some(0);
        app.state.outer_terminal_focus = Some(true);
        app.state.ensure_test_terminals();
        for terminal in app.state.terminals.values_mut() {
            terminal.set_detected_state(Some(Agent::Pi), AgentState::Working);
        }
        let terminal = app.state.workspaces[0].pane_state(root).unwrap();
        app.terminal_runtimes.insert(
            terminal.attached_terminal_id.clone(),
            TerminalRuntime::test_with_screen_bytes(20, 5, b"tty"),
        );
        app.state.agent_panel_sort = crate::app::state::AgentPanelSort::Priority;
        let mut projection = ShellProjection::new(&app, "status-boot");
        projection.wire(&app, None, None).unwrap();
        metadata::DIRTY_PANES_VISITED.with(|count| count.set(0));
        metadata::AGENT_ROWS_REBUILT.with(|count| count.set(0));
        metadata::CWD_PROBES.with(|count| count.set(0));
        app.handle_internal_event(crate::events::AppEvent::StateChanged {
            pane_id: root,
            agent: Some(Agent::Pi),
            state: AgentState::Idle,
            visible_blocker: false,
            visible_working: false,
            process_exited: false,
            observed_at: std::time::Instant::now(),
        });
        let request = app.render_dirty.take();
        assert!(!request.generic);
        assert_eq!(
            request.pane_metadata_sources,
            std::collections::HashSet::from([root])
        );
        assert!(projection.refresh_dirty_pane(&app, root));
        assert!(projection.has_prepared_location(None));
        let wire = projection.wire(&app, None, None).unwrap();
        assert_eq!(metadata::DIRTY_PANES_VISITED.with(std::cell::Cell::get), 1);
        assert_eq!(metadata::AGENT_ROWS_REBUILT.with(std::cell::Cell::get), 1);
        assert_eq!(metadata::CWD_PROBES.with(std::cell::Cell::get), 0);
        let mut fresh = ShellProjection::new(&app, "status-boot");
        assert!(wire.same(&fresh.wire(&app, None, None).unwrap()));
        assert_eq!(projection.completions(), fresh.completions());
    }

    #[test]
    fn incremental_metadata_matches_fresh_projection_and_wire_bytes() {
        use crate::app::state::{AgentPanelSort, TabBarStatusSegment};
        use crate::detect::{Agent, AgentState};
        use crate::workspace::Workspace;
        use std::time::{Duration, Instant};

        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = app::App::new(
            &crate::config::Config::default(),
            app::AppPolicy::TEST,
            None,
            rx,
            crate::api::EventHub::default(),
        );
        for _ in 0..3 {
            let mut workspace = Workspace::test_new("initial");
            workspace.test_split(ratatui::layout::Direction::Horizontal);
            workspace.test_add_tab(None);
            app.state.workspaces.push(workspace);
        }
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        let mut terminal_ids: Vec<_> = app.state.terminals.keys().cloned().collect();
        terminal_ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        for terminal in app.state.terminals.values_mut() {
            terminal.set_detected_state(Some(Agent::Pi), AgentState::Working);
        }
        let boot = "boot\"\\界";
        let mut incremental = ShellProjection::new(&app, boot);
        let initial = incremental.wire(&app, None, None).unwrap();
        let terminal = app.state.terminals.get_mut(&terminal_ids[0]).unwrap();
        terminal.set_detected_state(Some(Agent::Pi), AgentState::Blocked);
        metadata::AGENT_ROWS_REBUILT.with(|count| count.set(0));
        incremental.refresh(&app);
        assert_eq!(metadata::AGENT_ROWS_REBUILT.with(std::cell::Cell::get), 1);
        assert!(!initial.same(&incremental.wire(&app, None, None).unwrap()));

        let mut random = 0x75a1d235_u32;
        for step in 1..=240 {
            random = random.wrapping_mul(1664525).wrapping_add(1013904223);
            let wi = (random >> 16) as usize % app.state.workspaces.len();
            let ti = (random >> 8) as usize % app.state.workspaces[wi].tabs.len();
            let terminal = app
                .state
                .terminals
                .get_mut(&terminal_ids[(random >> 12) as usize % terminal_ids.len()])
                .unwrap();
            match random % 16 {
                0 => {
                    terminal.set_detected_state(Some(Agent::Pi), AgentState::Idle);
                }
                1 => {
                    terminal.set_detected_state(Some(Agent::Pi), AgentState::Working);
                }
                2 => {
                    terminal.set_terminal_title(Some(format!("tab {step} \n\t界\\\"")));
                }
                3 => {
                    terminal.last_agent_state_change_seq = Some(step);
                    terminal.last_agent_completion_seq = Some(step);
                    terminal.agent_name = Some(format!("agent-{step}"));
                }
                4 => terminal.cwd = format!("/new/{step}").into(),
                5 => app.state.workspaces[wi].tabs[ti].zoomed ^= true,
                6 => app.state.workspaces[wi].tabs[ti].custom_name = Some(format!("Tab {step}")),
                7 => app.state.workspaces[wi].custom_name = Some(format!("workspace {step}")),
                8 => {
                    app.state.workspaces[wi].cached_git_branch = Some(format!("branch-{step}"));
                    app.state.workspaces[wi].cached_git_ahead_behind = Some((wi + 1, ti));
                }
                9 => {
                    app.state.workspaces[wi].active_tab = ti;
                    app.state.active = Some(wi);
                }
                10 => app.state.workspaces[wi].tabs.swap(0, 1),
                11 => {
                    app.state.agent_panel_sort =
                        if app.state.agent_panel_sort == AgentPanelSort::Priority {
                            AgentPanelSort::Spaces
                        } else {
                            AgentPanelSort::Priority
                        };
                }
                12 => {
                    let pane = app.state.workspaces[wi].tabs[ti].layout.focused();
                    app.state.workspaces[wi].tabs[ti]
                        .panes
                        .get_mut(&pane)
                        .unwrap()
                        .seen ^= true;
                }
                13 => {
                    app.state.tab_bar_right = vec![
                        TabBarStatusSegment::Zoom,
                        TabBarStatusSegment::Text(Some(format!("note {step}"))),
                    ];
                    app.state.new_terminal_cwd = if step % 3 == 0 {
                        NewTerminalCwdConfig::Path("/a dir".into())
                    } else {
                        NewTerminalCwdConfig::Follow
                    };
                }
                14 => {
                    app.state.agent_view_override = if app.state.agent_view_override.is_some() {
                        None
                    } else {
                        Some(crate::api::schema::AgentViewSetParams {
                            source: "test.view".into(),
                            label: None,
                            filter: Some(crate::api::schema::AgentViewFilter::Eq {
                                field: crate::api::schema::AgentViewField::Builtin(
                                    crate::api::schema::AgentViewBuiltinField::WorkspaceId,
                                ),
                                value: crate::api::schema::AgentViewValue::Context {
                                    context:
                                        crate::api::schema::AgentViewContext::CurrentWorkspaceId,
                                },
                            }),
                            sort: Vec::new(),
                        })
                    };
                }
                _ => {
                    terminal.metadata_tokens.patch(
                        HashMap::from([("summary".into(), Some(format!("working {step}")))]),
                        Some(Duration::from_secs(1)),
                        Instant::now(),
                    );
                    if step % 3 == 0 {
                        terminal
                            .metadata_tokens
                            .expire_at(Instant::now() + Duration::from_secs(2));
                    }
                    terminal.set_agent_metadata(crate::terminal::AgentMetadataReport {
                        source: "test.metadata".into(),
                        agent_label: None,
                        applies_to_source: None,
                        title: Some(format!("title {step}")),
                        display_agent: None,
                        state_labels: HashMap::from([("working".into(), "busy".into())]),
                        clear_title: false,
                        clear_display_agent: false,
                        clear_state_labels: false,
                        ttl: Some(Duration::from_secs(30)),
                        seq: None,
                    });
                    if let Some(metadata) = terminal
                        .agent_metadata
                        .get_mut("test.metadata")
                        .filter(|_| step % 3 == 1)
                    {
                        metadata.ttl = Some(Duration::ZERO);
                    }
                }
            }
            incremental.refresh(&app);
            let mut observer = ClientShellLocation {
                focused_workspace_id: None,
                active_tab_ids: HashMap::new(),
            };
            let workspace_id = app.state.workspaces[wi].id.clone();
            observer.focus_tab(workspace_id, app.public_tab_id(wi, ti).unwrap());
            for (diagnostic, view) in [
                (None, None),
                (Some("config \\\"warning"), Some(&observer)),
                (None, None),
            ] {
                let wire = incremental.wire(&app, diagnostic, view).unwrap();
                let (expected, expected_completions) =
                    snapshot_with_completions(&app, boot, step, diagnostic, view);
                let (actual, actual_completions) =
                    incremental.prepare(&app, step, diagnostic, view);
                assert_eq!(actual, &expected, "step {step}");
                assert_eq!(actual_completions, &expected_completions, "step {step}");
                let protocol::ServerMessage::EndpointControl { data, .. } = wire.message(step)
                else {
                    panic!("expected snapshot control");
                };
                assert_eq!(
                    data,
                    serde_json::to_string(&expected).unwrap(),
                    "step {step}"
                );
            }
        }
    }

    #[test]
    fn shared_projection_uses_each_clients_workspace_and_tab() {
        use crate::app::state::TabBarStatusSegment;
        use crate::workspace::Workspace;

        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = app::App::new(
            &crate::config::Config::default(),
            app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let mut first = Workspace::test_new("First");
        first.id = "first".into();
        first.identity_cwd = "/first/root".into();
        let second_tab = first.test_add_tab(Some("Zoomed"));
        first.tabs[second_tab].zoomed = true;
        let zoomed_pane = first.tabs[second_tab].root_pane;
        first.tabs[second_tab]
            .panes
            .get_mut(&zoomed_pane)
            .unwrap()
            .right_click_passthrough = true;
        let zoomed_terminal = first.tabs[second_tab]
            .terminal_id(zoomed_pane)
            .unwrap()
            .clone();
        let mut second = Workspace::test_new("Second");
        second.id = "second".into();
        second.identity_cwd = "/second/root".into();
        let second_terminal = second.tabs[0]
            .terminal_id(second.tabs[0].root_pane)
            .unwrap()
            .clone();
        let mut empty = Workspace::test_new("Empty");
        empty.id = "empty".into();
        empty.identity_cwd = "/empty/root".into();
        empty.tabs.clear();
        empty.public_pane_numbers.clear();

        app.state.workspaces = vec![first, second, empty];
        app.state.active = Some(0);
        app.state.new_terminal_cwd = NewTerminalCwdConfig::Follow;
        app.state.tab_bar_right = vec![
            TabBarStatusSegment::Zoom,
            TabBarStatusSegment::Text(Some("status".into())),
        ];
        app.state.ensure_test_terminals();
        for (id, cwd, name, seq) in [
            (zoomed_terminal, "/first/child", "zoomed", 7),
            (second_terminal, "/second/root", "second", 8),
        ] {
            let terminal = app.state.terminals.get_mut(&id).unwrap();
            terminal.cwd = cwd.into();
            terminal.set_detected_state(
                Some(crate::detect::Agent::Pi),
                crate::detect::AgentState::Working,
            );
            terminal.agent_name = Some(name.into());
            terminal.last_agent_completion_seq = Some(seq);
        }

        let mut first_client = ClientShellLocation::default();
        first_client.focus_tab("first".into(), "first:t2".into());
        let mut second_client = ClientShellLocation::default();
        second_client.focus_tab("second".into(), "second:t1".into());
        let mut stale_client = ClientShellLocation::default();
        stale_client.focus_tab("second".into(), "second:t2".into());

        let mut projection = ShellProjection::new(&app, "boot");
        let first_expected = (
            2,
            Some("local"),
            &first_client,
            "first",
            "first:t2",
            "first:p2",
            "/first/child",
            true,
        );
        for (revision, diagnostic, location, workspace_id, tab_id, pane_id, first_cwd, zoomed) in [
            first_expected,
            (
                4,
                None,
                &second_client,
                "second",
                "second:t1",
                "second:p1",
                "/first/root",
                false,
            ),
            (
                5,
                None,
                &stale_client,
                "second",
                "second:t2",
                "first:p1",
                "/first/root",
                false,
            ),
            first_expected,
        ] {
            let (snapshot, completions) =
                projection.prepare(&app, revision, diagnostic, Some(location));
            assert_eq!(snapshot.boot_id, "boot");
            assert_eq!(snapshot.revision, revision);
            assert_eq!(snapshot.config_diagnostic.as_deref(), diagnostic);
            assert_eq!(snapshot.focused_workspace_id.as_deref(), Some(workspace_id));
            assert_eq!(snapshot.focused_tab_id.as_deref(), Some(tab_id));
            assert_eq!(snapshot.focused_pane_id.as_deref(), Some(pane_id));

            assert_eq!(
                snapshot
                    .workspaces
                    .iter()
                    .map(|workspace| (
                        workspace.workspace_id.as_str(),
                        workspace.focused,
                        workspace.active_tab_id.as_str(),
                        workspace.new_workspace_cwd.as_str(),
                    ))
                    .collect::<Vec<_>>(),
                [
                    (
                        "first",
                        workspace_id == "first",
                        if zoomed { "first:t2" } else { "first:t1" },
                        first_cwd,
                    ),
                    (
                        "second",
                        workspace_id == "second",
                        if tab_id == "second:t2" {
                            "second:t2"
                        } else {
                            "second:t1"
                        },
                        "/second/root",
                    ),
                    ("empty", false, "empty:t1", "/empty/root"),
                ],
            );
            assert_eq!(
                snapshot
                    .tabs
                    .iter()
                    .filter(|tab| tab.focused)
                    .map(|tab| tab.tab_id.as_str())
                    .collect::<Vec<_>>(),
                if tab_id == "second:t2" {
                    vec![]
                } else {
                    vec![tab_id]
                },
            );
            assert_eq!(
                snapshot
                    .panes
                    .iter()
                    .map(|pane| (
                        pane.pane_id.as_str(),
                        pane.cwd.as_deref(),
                        pane.foreground_cwd.as_deref(),
                        pane.focused,
                        pane.right_click_passthrough,
                    ))
                    .collect::<Vec<_>>(),
                [
                    (
                        "first:p1",
                        Some("/first/root"),
                        None,
                        pane_id == "first:p1",
                        false
                    ),
                    (
                        "first:p2",
                        Some("/first/child"),
                        None,
                        pane_id == "first:p2",
                        true
                    ),
                    (
                        "second:p1",
                        Some("/second/root"),
                        None,
                        pane_id == "second:p1",
                        false
                    ),
                ],
            );
            assert_eq!(
                snapshot
                    .agents
                    .iter()
                    .map(|agent| (agent.pane_id.as_str(), agent.focused))
                    .collect::<Vec<_>>(),
                [
                    ("first:p2", pane_id == "first:p2"),
                    ("second:p1", pane_id == "second:p1")
                ],
            );
            assert_eq!(
                snapshot
                    .tab_bar_right
                    .iter()
                    .map(|segment| (segment.text.as_str(), segment.accent))
                    .collect::<Vec<_>>(),
                if zoomed {
                    vec![("ZOOM", true), ("status", false)]
                } else {
                    vec![("status", false)]
                },
            );
            assert_eq!(
                *completions,
                EndpointAgentCompletions {
                    boot_id: "boot".into(),
                    revision,
                    completions: BTreeMap::from([("first:p2".into(), 7), ("second:p1".into(), 8)]),
                },
            );
        }
    }

    #[test]
    fn snapshot_projects_cached_release_and_update_facts() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = crate::app::App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.integration_recommendations.clear();
        app.state.update_available = Some("0.8.3".into());
        app.state.update_install_command = "herdr update".into();
        app.state.latest_release_notes_available = true;
        app.state.latest_release_notes = Some(crate::release_notes::ReleaseNotes {
            version: "0.8.3".into(),
            body: "### Changed\n- Client shell".into(),
            preview: true,
        });

        let snapshot = snapshot(&app, "boot", 7, None, None);

        assert_eq!(snapshot.update_available.as_deref(), Some("0.8.3"));
        assert_eq!(snapshot.update_install_command, "herdr update");
        assert!(snapshot.latest_release_notes_available);
        assert!(!snapshot.integration_updates_available);
        assert_eq!(
            snapshot.release_notes.as_ref().map(|notes| (
                notes.version.as_str(),
                notes.body.as_str(),
                notes.preview
            )),
            Some(("0.8.3", "### Changed\n- Client shell", true))
        );
    }

    #[test]
    fn snapshot_badges_only_outdated_integrations() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = crate::app::App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.integration_recommendations =
            vec![crate::integration::IntegrationRecommendation {
                target: crate::api::schema::IntegrationTarget::Claude,
                label: "claude",
                command: "claude",
                available: true,
                path: std::path::PathBuf::from("claude-hook"),
                state: crate::integration::IntegrationStatusKind::NotInstalled,
            }];

        assert!(!snapshot(&app, "boot", 1, None, None).integration_updates_available);

        app.state.integration_recommendations[0].state =
            crate::integration::IntegrationStatusKind::Outdated;
        assert!(snapshot(&app, "boot", 2, None, None).integration_updates_available);
    }

    #[test]
    fn split_hits_follow_released_border_and_gap_geometry() {
        let horizontal = crate::layout::SplitBorder {
            pos: 20,
            direction: ratatui::layout::Direction::Horizontal,
            ratio: 0.5,
            area: Rect::new(2, 3, 40, 12),
            path: vec![false],
        };
        assert_eq!(
            split_hit_rect(&horizontal, true, false, &[]),
            Some(Rect::new(20, 3, 1, 12))
        );
        assert_eq!(
            split_hit_rect(&horizontal, true, true, &[]),
            Some(Rect::new(19, 3, 2, 12))
        );
        assert_eq!(
            split_hit_rect(&horizontal, false, true, &[]),
            Some(Rect::new(19, 3, 1, 12))
        );
        assert_eq!(split_hit_rect(&horizontal, false, false, &[]), None);

        let vertical = crate::layout::SplitBorder {
            pos: 9,
            direction: ratatui::layout::Direction::Vertical,
            ratio: 0.5,
            area: Rect::new(2, 3, 40, 12),
            path: vec![true],
        };
        assert_eq!(
            split_hit_rect(&vertical, true, true, &[]),
            Some(Rect::new(2, 8, 40, 2))
        );

        let edge = crate::layout::SplitBorder {
            pos: 0,
            direction: ratatui::layout::Direction::Horizontal,
            ratio: 0.5,
            area: Rect::new(0, 0, 1, 4),
            path: Vec::new(),
        };
        assert_eq!(
            split_hit_rect(&edge, true, true, &[]),
            Some(Rect::new(0, 0, 1, 4))
        );
        assert_eq!(split_hit_rect(&edge, false, true, &[]), None);
        assert_eq!(
            split_hit_rect(&horizontal, false, true, &[Rect::new(19, 3, 1, 12)]),
            None
        );
    }
}
