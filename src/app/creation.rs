use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

use super::{
    api_helpers::{pane_agent_status, tab_attention_priority},
    App, Mode,
};
use crate::{
    api::schema::{AgentStatus, EventData, EventEnvelope, EventKind, PaneInfo, PaneScrollInfo},
    config::NewTerminalCwdConfig,
    layout::PaneId,
    pane::PaneState,
    terminal::{TerminalRuntime, TerminalState},
    workspace::{Tab, Workspace},
};

pub(crate) fn resolve_new_terminal_cwd(
    policy: &NewTerminalCwdConfig,
    follow_cwd: Option<PathBuf>,
) -> PathBuf {
    match policy {
        NewTerminalCwdConfig::Follow => follow_cwd
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("/")),
        NewTerminalCwdConfig::Home => std::env::var_os("HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("/")),
        NewTerminalCwdConfig::Current => {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
        }
        NewTerminalCwdConfig::Path(path) => crate::worktree::expand_tilde_path(path),
    }
}

pub(super) fn launch_cwd_for_terminal(
    terminal_id: &crate::terminal::TerminalId,
    terminals: &std::collections::HashMap<
        crate::terminal::TerminalId,
        crate::terminal::TerminalState,
    >,
    terminal_runtimes: &crate::terminal::TerminalRuntimeRegistry,
) -> Option<PathBuf> {
    terminal_runtimes
        .get(terminal_id)
        .and_then(|runtime| runtime.follow_cwd())
        .or_else(|| {
            terminals
                .get(terminal_id)
                .map(|terminal| terminal.cwd.clone())
        })
}

pub(crate) struct PaneProjection<'a> {
    pub(crate) pane_id: String,
    pub(crate) number: usize,
    pub(crate) pane: &'a PaneState,
    pub(crate) terminal: &'a TerminalState,
    pub(crate) runtime: Option<&'a TerminalRuntime>,
    #[cfg(test)]
    test_scroll_runtime: Option<&'a TerminalRuntime>,
}

impl<'a> PaneProjection<'a> {
    pub(super) fn cwds(&self) -> (Cow<'a, Path>, Option<PathBuf>) {
        let (cwd, foreground) = self
            .runtime
            .map(TerminalRuntime::projected_cwds)
            .unwrap_or_default();
        (
            cwd.map_or_else(|| Cow::Borrowed(self.terminal.cwd.as_path()), Cow::Owned),
            foreground,
        )
    }

    pub(crate) fn agent_status(&self) -> AgentStatus {
        pane_agent_status(self.terminal.state, self.pane.seen)
    }

    pub(super) fn into_pane_info(
        self,
        workspace_id: &str,
        tab_id: &str,
        focused: bool,
        cwd: &Path,
        foreground_cwd: Option<PathBuf>,
        include_scroll: bool,
    ) -> PaneInfo {
        let terminal = self.terminal;
        let presentation = terminal.effective_presentation();
        let agent_status = self.agent_status();
        let scroll_runtime = self.runtime;
        #[cfg(test)]
        let scroll_runtime = self.test_scroll_runtime.or(scroll_runtime);
        PaneInfo {
            pane_id: self.pane_id,
            terminal_id: terminal.id.to_string(),
            workspace_id: workspace_id.to_owned(),
            tab_id: tab_id.to_owned(),
            focused,
            cwd: Some(cwd.display().to_string()),
            foreground_cwd: foreground_cwd.map(|cwd| cwd.display().to_string()),
            restore_error: terminal.restore_error.clone(),
            label: terminal.manual_label.clone(),
            agent: terminal.effective_agent_label().map(str::to_owned),
            title: presentation.title,
            terminal_title: terminal.terminal_title.clone(),
            terminal_title_stripped: terminal.terminal_title_stripped(),
            display_agent: presentation.display_agent,
            agent_status,
            state_labels: presentation.state_labels,
            tokens: terminal.metadata_tokens.values(),
            agent_session: terminal_agent_session_info(terminal),
            scroll: include_scroll
                .then(|| scroll_runtime.and_then(TerminalRuntime::scroll_metrics))
                .flatten()
                .map(|metrics| PaneScrollInfo {
                    offset_from_bottom: metrics.offset_from_bottom as u64,
                    max_offset_from_bottom: metrics.max_offset_from_bottom as u64,
                    viewport_rows: metrics.viewport_rows as u64,
                }),
            revision: terminal.revision,
        }
    }
}

impl App {
    pub(super) fn seed_cwd_from_workspace(&self, ws_idx: usize) -> Option<PathBuf> {
        self.state
            .workspaces
            .get(ws_idx)?
            .resolved_identity_cwd_from(&self.state.terminals, &self.terminal_runtimes)
    }

    pub(super) fn launch_cwd_for_pane_in_workspace(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) -> Option<PathBuf> {
        let workspace = self.state.workspaces.get(ws_idx)?;
        let tab = workspace
            .tabs
            .get(workspace.find_tab_index_for_pane(pane_id)?)?;
        launch_cwd_for_terminal(
            tab.terminal_id(pane_id)?,
            &self.state.terminals,
            &self.terminal_runtimes,
        )
    }

    pub(super) fn focused_pane_cwd_in_workspace(&self, ws_idx: usize) -> Option<PathBuf> {
        let pane_id = self.state.workspaces.get(ws_idx)?.focused_pane_id()?;
        self.launch_cwd_for_pane_in_workspace(ws_idx, pane_id)
    }

    pub(crate) fn resolve_new_terminal_cwd(&self, follow_cwd: Option<PathBuf>) -> PathBuf {
        resolve_new_terminal_cwd(&self.state.new_terminal_cwd, follow_cwd)
    }

    pub(crate) fn resolved_new_workspace_cwd_from(&self, ws_idx: usize) -> PathBuf {
        let tab_idx = self
            .state
            .workspaces
            .get(ws_idx)
            .map(crate::workspace::Workspace::active_tab_index);
        self.resolved_new_workspace_cwd_from_tab(ws_idx, tab_idx)
    }

    fn resolved_new_workspace_cwd_from_tab(
        &self,
        ws_idx: usize,
        tab_idx: Option<usize>,
    ) -> PathBuf {
        let follow_cwd = tab_idx
            .and_then(|tab_idx| self.state.workspaces.get(ws_idx)?.tabs.get(tab_idx))
            .map(|tab| tab.layout.focused())
            .and_then(|pane_id| self.launch_cwd_for_pane_in_workspace(ws_idx, pane_id))
            .or_else(|| self.seed_cwd_from_workspace(ws_idx));
        self.resolve_new_terminal_cwd(follow_cwd)
    }

    pub(super) fn workspace_creation_source(&self) -> Option<usize> {
        if self.state.mode == Mode::Navigate
            && self.state.workspaces.get(self.state.selected).is_some()
        {
            return Some(self.state.selected);
        }

        self.state.active.or_else(|| {
            self.state
                .workspaces
                .get(self.state.selected)
                .map(|_| self.state.selected)
        })
    }

    pub(crate) fn create_workspace_with_options(
        &mut self,
        initial_cwd: PathBuf,
        focus: bool,
    ) -> std::io::Result<usize> {
        self.create_workspace_with_launch_env(initial_cwd, focus, Vec::new())
    }

    pub(crate) fn create_workspace_with_launch_env(
        &mut self,
        initial_cwd: PathBuf,
        focus: bool,
        extra_env: Vec<(String, String)>,
    ) -> std::io::Result<usize> {
        let (rows, cols) = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let (ws, terminal, runtime) = Workspace::new_with_extra_env(
            initial_cwd,
            rows,
            cols,
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            self.pane_host_terminal_appearance(),
            crate::pane::PaneShellConfig::new(&self.state.default_shell, self.state.shell_mode),
            self.event_tx.clone(),
            self.render_notify.clone(),
            self.render_dirty.clone(),
            extra_env,
        )?;
        self.terminal_runtimes.insert(terminal.id.clone(), runtime);
        self.state.terminals.insert(terminal.id.clone(), terminal);
        self.state.workspaces.push(ws);
        let idx = self.state.workspaces.len() - 1;
        self.state
            .remove_alias_shadowed_by_new_pane(self.state.workspaces[idx].tabs[0].root_pane);
        let workspace_id = self.state.workspaces[idx].id.clone();
        let root_pane = self.state.workspaces[idx].tabs[0].root_pane.raw();
        crate::logging::workspace_created(&workspace_id, root_pane);
        if focus || self.state.active.is_none() {
            self.state.switch_workspace(idx);
            self.state.mode = Mode::Terminal;
        }
        self.schedule_session_save();
        Ok(idx)
    }

    pub(super) fn collect_panes_for_workspace(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<crate::api::schema::PaneInfo>, (String, String)> {
        if let Some(workspace_id) = workspace_id {
            let Some(ws_idx) = self.parse_workspace_id(workspace_id) else {
                return Err((
                    "workspace_not_found".into(),
                    format!("workspace {workspace_id} not found"),
                ));
            };
            let Some(ws) = self.state.workspaces.get(ws_idx) else {
                return Err((
                    "workspace_not_found".into(),
                    format!("workspace {workspace_id} not found"),
                ));
            };
            Ok(self.pane_infos_in_workspace(ws_idx, ws).collect())
        } else {
            Ok(self
                .state
                .workspaces
                .iter()
                .enumerate()
                .flat_map(|(ws_idx, ws)| self.pane_infos_in_workspace(ws_idx, ws))
                .collect())
        }
    }

    fn pane_infos_in_workspace<'a>(
        &'a self,
        ws_idx: usize,
        ws: &'a Workspace,
    ) -> impl Iterator<Item = PaneInfo> + 'a {
        ws.tabs.iter().enumerate().flat_map(move |(tab_idx, tab)| {
            let tab_id = crate::workspace::public_tab_id_for_number(&ws.id, tab.number);
            let focused_tab = self.state.active == Some(ws_idx) && ws.active_tab == tab_idx;
            tab.layout
                .pane_ids()
                .into_iter()
                .filter_map(move |pane_id| {
                    let projected = self.project_pane(ws, tab, pane_id)?;
                    let (cwd, foreground) = projected.cwds();
                    Some(projected.into_pane_info(
                        &ws.id,
                        &tab_id,
                        focused_tab && tab.layout.focused() == pane_id,
                        &cwd,
                        foreground,
                        true,
                    ))
                })
        })
    }

    pub(crate) fn tab_info(
        &self,
        ws_idx: usize,
        tab_idx: usize,
    ) -> Option<crate::api::schema::TabInfo> {
        let ws = self.state.workspaces.get(ws_idx)?;
        let tab = ws.tabs.get(tab_idx)?;
        let (agg_state, seen) = tab
            .panes
            .values()
            .filter_map(|pane| {
                self.state
                    .terminals
                    .get(&pane.attached_terminal_id)
                    .map(|terminal| (terminal.state, pane.seen))
            })
            .max_by_key(|(state, seen)| tab_attention_priority(*state, *seen))
            .unwrap_or((crate::detect::AgentState::Unknown, true));
        Some(crate::api::schema::TabInfo {
            tab_id: self.public_tab_id(ws_idx, tab_idx)?,
            workspace_id: self.public_workspace_id(ws_idx),
            number: tab.number,
            label: ws.tab_display_name(tab_idx)?,
            focused: self.state.active == Some(ws_idx) && ws.active_tab == tab_idx,
            pane_count: tab.panes.len(),
            agent_status: pane_agent_status(agg_state, seen),
        })
    }

    pub(crate) fn emit_workspace_open_events(&mut self, ws_idx: usize) {
        let workspace_info = self.workspace_info(ws_idx);
        let Some(tab) = self.tab_info(ws_idx, 0) else {
            return;
        };
        let Some(root_pane) = self.root_pane_info(ws_idx, 0) else {
            return;
        };
        self.emit_event(EventEnvelope {
            event: EventKind::WorkspaceCreated,
            data: EventData::WorkspaceCreated {
                workspace: workspace_info,
            },
        });
        self.emit_tab_and_pane_created_events(tab, root_pane);
        self.emit_layout_updated_event(ws_idx, 0);
    }

    pub(crate) fn emit_tab_created_events(&mut self, ws_idx: usize, tab_idx: usize) {
        let Some(tab) = self.tab_info(ws_idx, tab_idx) else {
            return;
        };
        let Some(root_pane) = self.root_pane_info(ws_idx, tab_idx) else {
            return;
        };
        self.emit_tab_and_pane_created_events(tab, root_pane);
        self.emit_layout_updated_event(ws_idx, tab_idx);
    }

    fn emit_tab_and_pane_created_events(
        &mut self,
        tab: crate::api::schema::TabInfo,
        root_pane: crate::api::schema::PaneInfo,
    ) {
        self.emit_event(EventEnvelope {
            event: EventKind::TabCreated,
            data: EventData::TabCreated { tab },
        });
        self.emit_event(EventEnvelope {
            event: EventKind::PaneCreated,
            data: EventData::PaneCreated { pane: root_pane },
        });
    }

    pub(super) fn workspace_created_result(
        &self,
        ws_idx: usize,
    ) -> Option<crate::api::schema::ResponseResult> {
        Some(crate::api::schema::ResponseResult::WorkspaceCreated {
            workspace: self.workspace_info(ws_idx),
            tab: self.tab_info(ws_idx, 0)?,
            root_pane: self.root_pane_info(ws_idx, 0)?,
        })
    }

    pub(super) fn tab_created_result(
        &self,
        ws_idx: usize,
        tab_idx: usize,
    ) -> Option<crate::api::schema::ResponseResult> {
        Some(crate::api::schema::ResponseResult::TabCreated {
            tab: self.tab_info(ws_idx, tab_idx)?,
            root_pane: self.root_pane_info(ws_idx, tab_idx)?,
        })
    }

    pub(super) fn root_pane_info(
        &self,
        ws_idx: usize,
        tab_idx: usize,
    ) -> Option<crate::api::schema::PaneInfo> {
        let ws = self.state.workspaces.get(ws_idx)?;
        let tab = ws.tabs.get(tab_idx)?;
        self.pane_info_in_tab(ws_idx, ws, tab_idx, tab, tab.root_pane)
    }

    pub(super) fn pane_info(&self, ws_idx: usize, pane_id: PaneId) -> Option<PaneInfo> {
        let ws = self.state.workspaces.get(ws_idx)?;
        let tab_idx = ws.find_tab_index_for_pane(pane_id)?;
        self.pane_info_in_tab(ws_idx, ws, tab_idx, ws.tabs.get(tab_idx)?, pane_id)
    }

    fn pane_info_in_tab(
        &self,
        ws_idx: usize,
        ws: &Workspace,
        tab_idx: usize,
        tab: &Tab,
        pane_id: PaneId,
    ) -> Option<PaneInfo> {
        let projected = self.project_pane(ws, tab, pane_id)?;
        let (cwd, foreground) = projected.cwds();
        Some(projected.into_pane_info(
            &ws.id,
            &crate::workspace::public_tab_id_for_number(&ws.id, tab.number),
            self.state.active == Some(ws_idx)
                && ws.active_tab == tab_idx
                && tab.layout.focused() == pane_id,
            &cwd,
            foreground,
            true,
        ))
    }

    pub(crate) fn project_pane<'a>(
        &'a self,
        ws: &'a Workspace,
        tab: &'a Tab,
        pane_id: PaneId,
    ) -> Option<PaneProjection<'a>> {
        let pane = tab.panes.get(&pane_id)?;
        let terminal = self.state.terminals.get(&pane.attached_terminal_id)?;
        self.project_pane_state(ws, pane_id, pane, terminal)
    }

    pub(super) fn project_pane_state<'a>(
        &'a self,
        ws: &'a Workspace,
        pane_id: PaneId,
        pane: &'a PaneState,
        terminal: &'a TerminalState,
    ) -> Option<PaneProjection<'a>> {
        let number = ws.public_pane_number(pane_id)?;
        Some(PaneProjection {
            pane_id: crate::workspace::public_pane_id_for_number(&ws.id, number),
            number,
            pane,
            terminal,
            runtime: self.terminal_runtimes.get(&pane.attached_terminal_id),
            #[cfg(test)]
            test_scroll_runtime: ws
                .test_runtimes
                .get(&pane_id)
                .or_else(|| ws.tabs.iter().find_map(|tab| tab.runtimes.get(&pane_id))),
        })
    }

    pub(super) fn lookup_runtime(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) -> Option<(&crate::terminal::TerminalRuntime, String)> {
        let runtime =
            self.state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)?;
        Some((runtime, self.public_workspace_id(ws_idx)))
    }

    pub(super) fn lookup_runtime_sender(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) -> Option<&crate::terminal::TerminalRuntime> {
        self.state
            .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
    }

    pub(super) fn workspace_info(&self, index: usize) -> crate::api::schema::WorkspaceInfo {
        let ws = &self.state.workspaces[index];
        self.workspace_info_with_label(
            index,
            ws.display_name_from(&self.state.terminals, &self.terminal_runtimes),
        )
    }

    pub(crate) fn workspace_info_with_cwd(
        &self,
        index: usize,
        identity_cwd: &Path,
    ) -> crate::api::schema::WorkspaceInfo {
        let ws = &self.state.workspaces[index];
        let label = ws
            .custom_name
            .clone()
            .unwrap_or_else(|| ws.automatic_display_name_for_cwd(identity_cwd));
        self.workspace_info_with_label(index, label)
    }

    fn workspace_info_with_label(
        &self,
        index: usize,
        label: String,
    ) -> crate::api::schema::WorkspaceInfo {
        let ws = &self.state.workspaces[index];
        let (agg_state, seen) = ws.aggregate_state(&self.state.terminals);
        crate::api::schema::WorkspaceInfo {
            workspace_id: self.public_workspace_id(index),
            number: index + 1,
            label,
            focused: self.state.active == Some(index),
            pane_count: ws.public_pane_numbers.len(),
            tab_count: ws.tabs.len(),
            active_tab_id: self.public_tab_id(index, ws.active_tab).unwrap_or_else(|| {
                crate::workspace::public_tab_id_for_number(&ws.id, ws.active_tab + 1)
            }),
            agent_status: pane_agent_status(agg_state, seen),
            tokens: ws.metadata_tokens.values(),
            worktree: ws
                .worktree_space()
                .map(|space| crate::api::schema::WorkspaceWorktreeInfo {
                    repo_key: space.key.clone(),
                    repo_name: space.label.clone(),
                    repo_root: space.repo_root.display().to_string(),
                    checkout_path: space.checkout_path.display().to_string(),
                    is_linked_worktree: space.is_linked_worktree,
                }),
        }
    }
}

pub(super) fn terminal_agent_session_info(
    terminal: &crate::terminal::TerminalState,
) -> Option<crate::api::schema::AgentSessionInfo> {
    if let Some(authority) = terminal.hook_authority.as_ref() {
        if let Some(session_ref) = authority.session_ref.as_ref() {
            return Some(crate::api::schema::AgentSessionInfo {
                source: authority.source.clone(),
                agent: authority.agent_label.clone(),
                kind: session_ref.kind,
                value: session_ref.value.clone(),
            });
        }
    }

    terminal
        .persisted_agent_session
        .as_ref()
        .map(|session| crate::api::schema::AgentSessionInfo {
            source: session.source.clone(),
            agent: session.agent.clone(),
            kind: session.session_ref.kind,
            value: session.session_ref.value.clone(),
        })
}
