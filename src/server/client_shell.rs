use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap};

use ratatui::layout::Rect;

use crate::app;
use crate::config::NewTerminalCwdConfig;
use crate::protocol::{self, endpoint::EndpointAgentCompletions, FrameData};
use crate::server::clients::ClientShellLocation;
use crate::terminal::TerminalRuntime;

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
}

struct TabProjection {
    workspace_idx: usize,
    tab_idx: usize,
    pane_id: Option<String>,
    pane_row: Option<usize>,
    agent_row: Option<usize>,
    follow_cwd: OnceCell<Option<String>>,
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
        let mut agents = Vec::new();
        let mut completions = BTreeMap::new();
        let fixed_launch_cwd =
            (!matches!(app.state.new_terminal_cwd, NewTerminalCwdConfig::Follow))
                .then(|| app.resolve_new_terminal_cwd(None).display().to_string());

        for (workspace_idx, workspace) in app.state.workspaces.iter().enumerate() {
            let identity_cwd = workspace
                .resolved_identity_cwd_from(&app.state.terminals, &app.terminal_runtimes)
                .unwrap_or_else(|| workspace.identity_cwd.clone());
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
                for pane_id in tab.layout.pane_ids() {
                    let Some(pane) = app.project_pane(workspace, tab, pane_id) else {
                        continue;
                    };
                    let terminal = pane.terminal;
                    if terminal.is_agent_terminal() {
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
                            agent: terminal.effective_agent_label().map(str::to_owned),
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
                    let cwd = if tab_idx == 0 && pane_id == tab.root_pane {
                        identity_cwd.display().to_string()
                    } else {
                        pane.cwd().display().to_string()
                    };
                    panes.push(protocol::ClientShellPane {
                        pane_id: pane.pane_id,
                        workspace_id: workspace.id.clone(),
                        tab_id: info.tab_id.clone(),
                        label: terminal.manual_label.clone(),
                        cwd: Some(cwd),
                        foreground_cwd: pane
                            .runtime
                            .and_then(TerminalRuntime::foreground_cwd)
                            .map(|cwd| cwd.display().to_string()),
                        focused: false,
                        right_click_passthrough: pane.pane.right_click_passthrough,
                    });
                }
                tab_rows.insert(info.tab_id.clone(), tabs.len());
                tabs.push(TabProjection {
                    workspace_idx,
                    tab_idx,
                    pane_id: workspace.public_pane_number(focused).map(|number| {
                        crate::workspace::public_pane_id_for_number(&workspace.id, number)
                    }),
                    pane_row,
                    agent_row,
                    follow_cwd: OnceCell::new(),
                });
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
        }
    }

    pub(super) fn prepare(
        &mut self,
        app: &app::App,
        revision: u64,
        config_diagnostic: Option<&str>,
        location: Option<&ClientShellLocation>,
    ) -> (&protocol::ClientShellSnapshot, &EndpointAgentCompletions) {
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

        self.snapshot.revision = revision;
        self.completions.revision = revision;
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
            }
            if let Some(index) = focused_tab_row {
                self.snapshot.tabs[index].focused = true;
            }
            self.focused_tab_row = focused_tab_row;
        }
        if self.focused_pane_tab != focused_pane_tab {
            for (tab, focused) in [(self.focused_pane_tab, false), (focused_pane_tab, true)] {
                if let Some(tab) = tab.map(|index| &self.tabs[index]) {
                    if let Some(row) = tab.pane_row {
                        self.snapshot.panes[row].focused = focused;
                    }
                    if let Some(row) = tab.agent_row {
                        self.snapshot.agents[row].focused = focused;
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
            update_text(&mut workspace.active_tab_id, active_tab_id);
            update_text(&mut workspace.new_workspace_cwd, launch_cwd);
            workspace.focused = focused_workspace_id == Some(workspace.workspace_id.as_str());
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

pub(super) struct RenderedPaneSurface {
    pub(super) frame: FrameData,
    pub(super) panes: Vec<protocol::PaneSurfacePane>,
    pub(super) splits: Vec<protocol::PaneSurfaceSplit>,
    pub(super) popup: Option<Box<protocol::ClientShellPopupSurface>>,
    pub(super) graphics: protocol::SurfaceGraphicsScene,
    pub(super) graphics_delivery: crate::kitty_graphics::surface::DeliveryCache,
    pub(super) graphics_sources: crate::kitty_graphics::surface::SourceFiles,
}

#[derive(Debug)]
pub(super) enum SurfaceRenderDeferred {
    Synchronized,
    Changed,
}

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
    let layout = crate::ui::compute_tab_surface_for(
        &app.state,
        &app.terminal_runtimes,
        target,
        area,
        resize_panes,
        cell_size,
    );
    let mut content_revisions_before = std::collections::HashMap::new();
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
                content_revisions_before.insert(pane.id, (epoch, revision));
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
                Ok(epoch)
            })
            .transpose()?
    } else {
        None
    };
    let (buffer, cursor, hyperlinks, layout) =
        crate::server::render_stream::render_tab_surface_virtual(
            &app.state,
            &app.terminal_runtimes,
            layout,
            area,
        );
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
                            scroll: runtime.and_then(|runtime| runtime.scroll_metrics()).map(
                                |metrics| protocol::PaneSurfaceScrollMetrics {
                                    offset_from_bottom: metrics.offset_from_bottom as u64,
                                    max_offset_from_bottom: metrics.max_offset_from_bottom as u64,
                                    viewport_rows: metrics.viewport_rows as u64,
                                },
                            ),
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
    let popup = show_popup
        .then(|| render_popup_surface(app, area, resize_panes, cell_size))
        .flatten();
    let (graphics, next_graphics_delivery, graphics_sources) =
        crate::server::client_shell_graphics::collect(
            app,
            &layout.pane_infos,
            &layout.split_borders,
            popup.as_deref(),
            target,
            cell_size,
            graphics_delivery,
            client_id,
        );
    if let Some(target) = target {
        for (&pane_id, &(epoch, _)) in &content_revisions_before {
            if let Some(runtime) = app.state.runtime_for_pane_in_workspace(
                &app.terminal_runtimes,
                target.workspace_index,
                pane_id,
            ) {
                let (synchronized, after_epoch) = runtime.synchronized_output_state();
                if synchronized {
                    return Err(SurfaceRenderDeferred::Synchronized);
                }
                if after_epoch != epoch {
                    return Err(SurfaceRenderDeferred::Changed);
                }
            }
        }
    }
    if let Some(before) = popup_revision_before {
        if let Some(runtime) = app
            .state
            .popup_pane
            .as_ref()
            .and_then(|popup| app.terminal_runtimes.get(&popup.terminal_id))
        {
            let (synchronized, after_epoch) = runtime.synchronized_output_state();
            if synchronized {
                return Err(SurfaceRenderDeferred::Synchronized);
            }
            if after_epoch != before {
                return Err(SurfaceRenderDeferred::Changed);
            }
        }
    }
    Ok(RenderedPaneSurface {
        frame: FrameData::from_ratatui_buffer_with_hyperlinks(&buffer, cursor, &hyperlinks),
        panes,
        splits,
        popup,
        graphics,
        graphics_delivery: next_graphics_delivery,
        graphics_sources,
    })
}

fn render_popup_surface(
    app: &app::App,
    area: Rect,
    resize_runtime: bool,
    cell_size: crate::kitty_graphics::HostCellSize,
) -> Option<Box<protocol::ClientShellPopupSurface>> {
    let popup = app.state.popup_pane.as_ref()?;
    let geometry = if resize_runtime {
        resize_popup_runtime(app, area, cell_size)?
    } else {
        crate::popup_size::resolve_popup_geometry(popup.width, popup.height, area)?
    };
    let runtime = app.terminal_runtimes.get(&popup.terminal_id)?;
    let content_area = Rect::new(0, 0, geometry.inner.width, geometry.inner.height);
    let (buffer, cursor) =
        crate::server::render_stream::render_terminal_virtual(runtime, content_area);
    let hyperlinks = runtime.visible_hyperlinks(content_area);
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
    Some(Box::new(protocol::ClientShellPopupSurface {
        terminal_id: popup.terminal_id.to_string(),
        title,
        width: popup.width.map(client_popup_size),
        height: popup.height.map(client_popup_size),
        frame: FrameData::from_ratatui_buffer_with_hyperlinks(&buffer, cursor, &hyperlinks),
        mouse_reporting: runtime.mouse_reporting_enabled(),
        sgr_pixel_mouse: runtime.sgr_pixel_mouse_enabled(),
        pixel_width,
        pixel_height,
    }))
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
