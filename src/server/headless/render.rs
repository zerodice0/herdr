use super::*;

use crate::protocol::endpoint::EndpointAgentCompletions;
use crate::server::client_shell::{ShellProjection, SnapshotBytes};

fn append_control_frame(framed: &mut Vec<u8>, message: &ServerMessage) -> io::Result<()> {
    let start = framed.len();
    protocol::write_message(framed, message).map_err(io::Error::other)?;
    let claimed = framed.len() - start - 4;
    if claimed > MAX_FRAME_SIZE {
        return Err(io::Error::other(protocol::FramingError::Oversized {
            claimed,
            max: MAX_FRAME_SIZE,
        }));
    }
    Ok(())
}

struct ShellStateWire {
    snapshot: SnapshotBytes,
    completions: Arc<EndpointAgentCompletions>,
    includes_view: bool,
    framed: Arc<Vec<u8>>,
}

fn shell_state_update<'a>(
    app: &app::App,
    projection: &mut ShellProjection,
    client: &ClientConnection,
    diagnostic: Option<&str>,
    wires: &'a mut Vec<ShellStateWire>,
) -> io::Result<Option<&'a ShellStateWire>> {
    let candidate = projection
        .wire(app, diagnostic, client.shell_location.as_ref())
        .map_err(io::Error::other)?;
    let completions = projection.completions();
    let view = app.state.agent_view_override.as_ref();
    if client
        .shell_snapshot
        .as_ref()
        .is_some_and(|prev| candidate.same(prev))
        && client
            .shell_agent_completions
            .as_ref()
            .is_some_and(|prev| prev.completions == completions.completions)
        && client.shell_agent_view.as_ref() == view
    {
        return Ok(None);
    }
    let revision = client.shell_projection_revision.saturating_add(1);
    let includes_view = view.is_some() || client.shell_agent_view.is_some();
    let index = if let Some(index) = wires.iter().position(|wire| {
        wire.completions.revision == revision
            && wire.includes_view == includes_view
            && wire.snapshot.same(&candidate)
    }) {
        index
    } else {
        let mut completions = completions.clone();
        completions.revision = revision;
        let mut framed = Vec::new();
        if includes_view {
            let message = protocol::endpoint::agent_view_projection_message(
                &completions.boot_id,
                revision,
                view,
            )
            .map_err(io::Error::other)?;
            append_control_frame(&mut framed, &message)?;
        }
        let message = protocol::endpoint::agent_completions_message(&completions)
            .map_err(io::Error::other)?;
        append_control_frame(&mut framed, &message)?;
        append_control_frame(&mut framed, &candidate.message(revision))?;
        wires.push(ShellStateWire {
            snapshot: candidate,
            completions: Arc::new(completions),
            includes_view,
            framed: Arc::new(framed),
        });
        wires.len() - 1
    };
    Ok(Some(&wires[index]))
}

fn publish_shell_state(
    client: &mut ClientConnection,
    wire: &ShellStateWire,
    view: Option<&api::schema::AgentViewSetParams>,
) -> bool {
    let Some(writer) = client.writer.as_ref() else {
        return false;
    };
    if writer.control.send_state(Arc::clone(&wire.framed)).is_err() {
        return false;
    }
    client.shell_snapshot = Some(wire.snapshot.clone());
    client.shell_agent_completions = Some(Arc::clone(&wire.completions));
    client.shell_agent_view = view.cloned();
    client.shell_projection_revision = wire.completions.revision;
    true
}

impl HeadlessServer {
    pub(super) fn stream_pane_metadata(&mut self, panes: &HashSet<crate::layout::PaneId>) -> bool {
        let Some(projection) = self.shell_projection.as_mut() else {
            return false;
        };
        if self.app.state.popup_pane.is_some() {
            return false;
        }
        for &pane in panes {
            if !projection.refresh_dirty_pane(&self.app, pane) {
                return false;
            }
        }

        let mut wires = Vec::new();
        let view = self.app.state.agent_view_override.as_ref();
        let mut broken = Vec::new();
        let mut needs_full = false;
        for (&client_id, client) in &mut self.clients {
            if !client.is_shell_client() || client.writer.is_none() {
                continue;
            }
            if !projection.has_prepared_location(client.shell_location.as_ref()) {
                needs_full = true;
                continue;
            }
            let diagnostic = if client.shell_uses_endpoint_keybindings {
                self.server_config_diagnostic.as_deref()
            } else {
                self.server_config_diagnostic_without_keybindings.as_deref()
            };
            let wire =
                match shell_state_update(&self.app, projection, client, diagnostic, &mut wires) {
                    Ok(None) => continue,
                    Ok(Some(wire)) => wire,
                    Err(err) => {
                        warn!(client_id, err = %err, "failed to encode endpoint shell state");
                        broken.push(client_id);
                        continue;
                    }
                };
            let pending_surface = if client.shell_surface_active {
                if client.deferred_render() != DeferredRender::None
                    || self.native_graphics.is_pending(client_id)
                {
                    needs_full = true;
                    continue;
                }
                let revision = wire.completions.revision;
                let Some(surface) = client
                    .render_state
                    .prepare_metadata_projection(&self.client_shell_boot_id, revision)
                else {
                    needs_full = true;
                    continue;
                };
                match Self::frame_server_message(surface.message()) {
                    Ok(encoded) => Some((surface, encoded)),
                    Err(_) => {
                        needs_full = true;
                        continue;
                    }
                }
            } else {
                None
            };
            if !publish_shell_state(client, wire, view) {
                broken.push(client_id);
                continue;
            }
            if let Some((surface, encoded)) = pending_surface {
                let Some(writer) = client.writer.as_ref() else {
                    continue;
                };
                match writer.render.try_send(encoded) {
                    Ok(()) => client.render_state.commit_sent_frame(surface),
                    Err(std::sync::mpsc::TrySendError::Full(_)) => client.defer_full_render(),
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => broken.push(client_id),
                }
            }
        }
        for client_id in broken {
            self.remove_client_and_resize_if_needed(client_id);
        }
        if !needs_full {
            crate::render_prof::event("metadata_render.invoke");
        }
        !needs_full
    }

    pub(super) fn note_interactive_input(&mut self, pane_id: crate::layout::PaneId, now: Instant) {
        self.interactive_input_deadlines
            .retain(|_, deadline| *deadline > now);
        self.interactive_input_deadlines
            .insert(pane_id, now + INTERACTIVE_RENDER_WINDOW);
    }

    /// Treats a new popup's first output like an answer to input: opening the popup
    /// was the input. The same window and budget still bound sustained output.
    pub(super) fn note_popup_first_output(&mut self, now: Instant) {
        let Some(pane_id) = self.app.popup_awaiting_first_output else {
            return;
        };
        if self
            .app
            .render_dirty
            .has_pending_visible_pty_source(|source| source == pane_id)
        {
            self.app.popup_awaiting_first_output = None;
            self.note_interactive_input(pane_id, now);
        }
    }

    pub(super) fn can_render_interactive(&self, now: Instant) -> bool {
        if self.interactive_render_budget.is_some_and(|(epoch, used)| {
            now.duration_since(epoch) < crate::app::MIN_RENDER_INTERVAL
                && used >= INTERACTIVE_RENDER_BUDGET
        }) {
            return false;
        }
        self.app
            .render_dirty
            .has_pending_visible_pty_source(|pane_id| {
                self.interactive_input_deadlines
                    .get(&pane_id)
                    .is_some_and(|deadline| *deadline > now)
            })
    }

    pub(super) fn record_interactive_render(&mut self, now: Instant) {
        let (epoch, used) = self.interactive_render_budget.get_or_insert((now, 0));
        if now.duration_since(*epoch) >= crate::app::MIN_RENDER_INTERVAL {
            *epoch = now;
            *used = 0;
        }
        *used += 1;
    }

    fn shell_focused_runtime(
        &self,
        client_id: u64,
    ) -> Option<(&crate::terminal::TerminalRuntime, crate::layout::PaneId)> {
        if self.popup_owner_tab_id == self.shell_tab_id_for_client(client_id) {
            if let Some(popup) = &self.app.state.popup_pane {
                return self
                    .app
                    .terminal_runtimes
                    .get(&popup.terminal_id)
                    .map(|runtime| (runtime, popup.pane_id));
            }
        }
        let target = self.shell_target_for_client(client_id)?;
        let tab = self
            .app
            .state
            .workspaces
            .get(target.workspace_index)?
            .tabs
            .get(target.tab_index)?;
        let pane_id = tab.layout.focused();
        self.app
            .state
            .runtime_for_pane_in_workspace(
                &self.app.terminal_runtimes,
                target.workspace_index,
                pane_id,
            )
            .map(|runtime| (runtime, pane_id))
    }

    /// Whether a pane the client shows asked for SGR pixel mouse reports. Host
    /// reports go to whichever pane is under the pointer, so an unfocused pane
    /// needs pixels from the host too (#4750); others get them as cells.
    fn shell_visible_pane_wants_sgr_pixels(&self, client_id: u64) -> bool {
        if self
            .shell_focused_runtime(client_id)
            .is_some_and(|(runtime, _)| runtime.sgr_pixel_mouse_enabled())
        {
            return true;
        }
        let Some(target) = self.shell_target_for_client(client_id) else {
            return false;
        };
        let Some(tab) = self
            .app
            .state
            .workspaces
            .get(target.workspace_index)
            .and_then(|workspace| workspace.tabs.get(target.tab_index))
        else {
            return false;
        };
        if tab.zoomed {
            return false;
        }
        tab.layout.pane_ids().into_iter().any(|pane_id| {
            self.app
                .state
                .runtime_for_pane_in_workspace(
                    &self.app.terminal_runtimes,
                    target.workspace_index,
                    pane_id,
                )
                .is_some_and(crate::terminal::TerminalRuntime::sgr_pixel_mouse_enabled)
        })
    }

    pub(super) fn stream_host_mouse_capture_mode(&mut self) {
        let requested = self
            .clients
            .iter()
            .filter_map(|(&client_id, client)| match &client.mode {
                ClientConnectionMode::ClientShell => {
                    let focused = client
                        .shell_surface_active
                        .then(|| self.shell_focused_runtime(client_id))
                        .flatten();
                    let child_requests_mouse =
                        focused.is_some_and(|(runtime, _)| runtime.mouse_reporting_enabled());
                    let sgr_pixels = client.pixel_mouse
                        && client.shell_surface_active
                        && self.shell_visible_pane_wants_sgr_pixels(client_id);
                    Some((
                        client_id,
                        client.shell_surface_active
                            && (client.shell_mouse_capture || child_requests_mouse),
                        client.shell_surface_active && sgr_pixels,
                    ))
                }
                ClientConnectionMode::TerminalAttach { terminal_id } => {
                    let runtime = self.runtime_for_terminal_id_string(terminal_id);
                    let child_requests_mouse = runtime
                        .is_some_and(crate::terminal::TerminalRuntime::mouse_reporting_enabled);
                    let sgr_pixels = child_requests_mouse
                        && client.pixel_mouse
                        && runtime
                            .is_some_and(crate::terminal::TerminalRuntime::sgr_pixel_mouse_enabled);
                    Some((client_id, child_requests_mouse, sgr_pixels))
                }
                ClientConnectionMode::TerminalPending
                | ClientConnectionMode::TerminalObserve { .. } => None,
            })
            .collect::<Vec<_>>();

        let mut broken_clients = Vec::new();
        for (client_id, enabled, sgr_pixels) in requested {
            let Some(client) = self.clients.get_mut(&client_id) else {
                continue;
            };
            if client.host_mouse_capture_active == Some(enabled)
                && client.host_sgr_pixels_active == Some(sgr_pixels)
            {
                continue;
            }
            let Some(writer) = &client.writer else {
                continue;
            };
            let serialized = match Self::frame_server_message(&ServerMessage::MouseCapture {
                enabled,
                sgr_pixels,
            }) {
                Ok(framed) => framed,
                Err(err) => {
                    warn!(err = %err, "failed to serialize mouse capture mode for client");
                    continue;
                }
            };
            if writer.control.send(serialized).is_err() {
                debug!(
                    client_id,
                    "client writer channel closed during mouse capture update"
                );
                broken_clients.push(client_id);
                continue;
            }
            client.host_mouse_capture_active = Some(enabled);
            client.host_sgr_pixels_active = Some(sgr_pixels);
        }

        for client_id in broken_clients {
            self.remove_client_and_resize_if_needed(client_id);
        }
    }

    pub(super) fn stream_direct_terminal_keyboard_mode(&mut self) {
        let shell_modes = self
            .clients
            .iter()
            .filter(|(_, client)| client.is_shell_client())
            .map(|(&client_id, client)| {
                let report_all = client.shell_surface_active
                    && self
                        .shell_focused_runtime(client_id)
                        .is_some_and(|(runtime, _)| {
                            let protocol = runtime.keyboard_protocol();
                            protocol.reports_all_keys()
                                || (protocol.reports_event_types()
                                    && runtime.modify_other_keys_level() > 0)
                        });
                (client_id, report_all)
            })
            .collect::<Vec<_>>();
        let mut broken_clients = Vec::new();
        for (client_id, report_all) in shell_modes {
            let Some(client) = self.clients.get_mut(&client_id) else {
                continue;
            };
            if client.host_keyboard_report_all_active == Some(report_all) {
                continue;
            }
            let Some(writer) = &client.writer else {
                continue;
            };
            let serialized = match Self::frame_server_message(
                &ServerMessage::ClientShellKeyboardReportAll {
                    enabled: report_all,
                },
            ) {
                Ok(serialized) => serialized,
                Err(err) => {
                    warn!(err = %err, "failed to serialize client shell keyboard report-all mode");
                    continue;
                }
            };
            if writer.control.send(serialized).is_err() {
                broken_clients.push(client_id);
                continue;
            }
            client.host_keyboard_report_all_active = Some(report_all);
        }

        let requested = self
            .clients
            .iter()
            .filter_map(|(&client_id, client)| {
                let ClientConnectionMode::TerminalAttach { terminal_id } = &client.mode else {
                    return None;
                };
                let (flags, modify_other_keys_level) = self
                    .runtime_for_terminal_id_string(terminal_id)
                    .map_or((0, 0), |runtime| {
                        let flags = match runtime.keyboard_protocol() {
                            crate::input::KeyboardProtocol::Legacy => 0,
                            crate::input::KeyboardProtocol::Kitty { flags } => flags,
                        };
                        (flags, runtime.modify_other_keys_level())
                    });
                Some((client_id, flags, modify_other_keys_level))
            })
            .collect::<Vec<_>>();

        for (client_id, flags, modify_other_keys_level) in requested {
            let Some(client) = self.clients.get_mut(&client_id) else {
                continue;
            };
            if client.host_keyboard_protocol_active == Some((flags, modify_other_keys_level)) {
                continue;
            }
            let Some(writer) = &client.writer else {
                continue;
            };
            let serialized =
                match Self::frame_server_message(&ServerMessage::DirectTerminalKeyboardProtocol {
                    flags,
                    modify_other_keys_level,
                }) {
                    Ok(framed) => framed,
                    Err(err) => {
                        warn!(err = %err, "failed to serialize direct terminal keyboard mode");
                        continue;
                    }
                };
            if writer.control.send(serialized).is_err() {
                debug!(
                    client_id,
                    "client writer channel closed during direct terminal keyboard update"
                );
                broken_clients.push(client_id);
                continue;
            }
            client.host_keyboard_protocol_active = Some((flags, modify_other_keys_level));
        }

        for client_id in broken_clients {
            self.remove_client_and_resize_if_needed(client_id);
        }
    }

    pub(super) fn has_pending_presentation_work(&self, needs_full_render: bool) -> bool {
        needs_full_render || self.app.render_dirty.is_pending()
    }

    pub(super) fn sync_immediate_pty_sources(&self) {
        self.app
            .render_dirty
            .set_pty_render_targets(self.pty_render_targets());
    }

    fn pty_render_targets(&self) -> HashMap<crate::layout::PaneId, bool> {
        let mut targets = HashMap::new();
        let mut direct_terminal_targets = HashSet::new();
        let popup = self.app.state.popup_pane.as_ref();
        let mut add_pane = |pane_id, terminal_id: Option<&crate::terminal::TerminalId>| {
            targets.entry(pane_id).or_insert(false);
            if let Some(source) = terminal_id
                .and_then(|id| self.app.terminal_runtimes.get(id))
                .map(crate::terminal::TerminalRuntime::source_pane_id)
                .filter(|source| *source != pane_id)
            {
                targets.insert(source, true);
            }
        };
        for (&client_id, client) in &self.clients {
            if client.writer.is_none() {
                continue;
            }
            match &client.mode {
                ClientConnectionMode::ClientShell if client.shell_surface_active => {
                    let Some(target) = self.shell_target_for_client(client_id) else {
                        continue;
                    };
                    let Some(tab) = self
                        .app
                        .state
                        .workspaces
                        .get(target.workspace_index)
                        .and_then(|workspace| workspace.tabs.get(target.tab_index))
                    else {
                        continue;
                    };
                    let (cols, rows) = client.terminal_size;
                    let area = Rect::new(0, 0, cols, rows);
                    if tab.zoomed {
                        let pane_id = tab.layout.focused();
                        add_pane(pane_id, tab.terminal_id(pane_id));
                    } else {
                        for pane in tab.layout.panes(area) {
                            if !pane.rect.is_empty() {
                                add_pane(pane.id, tab.terminal_id(pane.id));
                            }
                        }
                    }
                    if let Some(popup) = popup.filter(|_| {
                        self.popup_owner_tab_id == self.shell_tab_id_for_client(client_id)
                            && crate::ui::popup_pane_rects(&self.app.state, area).is_some()
                    }) {
                        add_pane(popup.pane_id, Some(&popup.terminal_id));
                    }
                }
                ClientConnectionMode::TerminalAttach { terminal_id }
                | ClientConnectionMode::TerminalObserve { terminal_id } => {
                    direct_terminal_targets.insert(terminal_id.as_str());
                }
                ClientConnectionMode::ClientShell | ClientConnectionMode::TerminalPending => {}
            }
        }
        if !direct_terminal_targets.is_empty() {
            for (&pane_id, pane) in self
                .app
                .state
                .workspaces
                .iter()
                .flat_map(|workspace| workspace.tabs.iter().flat_map(|tab| &tab.panes))
            {
                if direct_terminal_targets.contains(pane.attached_terminal_id.as_str()) {
                    add_pane(pane_id, Some(&pane.attached_terminal_id));
                }
            }
            if let Some(popup) =
                popup.filter(|popup| direct_terminal_targets.contains(popup.terminal_id.as_str()))
            {
                add_pane(popup.pane_id, Some(&popup.terminal_id));
            }
            // A direct client can keep a terminal visible after its layout pane is
            // gone. Its PTY still publishes using the original pane ID.
            for terminal_id in direct_terminal_targets {
                if let Some(runtime) = self
                    .app
                    .state
                    .terminals
                    .get(terminal_id)
                    .and_then(|terminal| self.app.terminal_runtimes.get(&terminal.id))
                {
                    targets.entry(runtime.source_pane_id()).or_insert(false);
                }
            }
        }
        targets
    }

    #[cfg(test)]
    pub(super) fn pty_sources_visible_to_any_render_target(
        &self,
        sources: &HashSet<crate::layout::PaneId>,
    ) -> bool {
        let targets = self.pty_render_targets();
        sources.iter().any(|pane_id| targets.contains_key(pane_id))
    }

    pub(super) fn render_and_stream(&mut self) {
        self.render_and_stream_with_graphics_limit(MAX_GRAPHICS_FRAME_SIZE);
    }

    #[cfg(all(test, unix))]
    pub(super) fn render_and_stream_with_test_graphics_limit(&mut self, max: usize) {
        self.render_and_stream_with_graphics_limit(max);
    }

    fn render_and_stream_with_graphics_limit(&mut self, graphics_frame_limit: usize) {
        let full_started = crate::render_prof::timer();
        let render_targets = render_targets(&self.clients, self.foreground_client_id);

        if render_targets.is_empty() {
            let (cols, rows) = self.effective_size;
            let area = Rect::new(0, 0, cols, rows);
            let resize_panes = self.app.state.view.pane_infos.is_empty();
            if resize_panes {
                crate::ui::compute_view_with_runtime_registry(
                    &mut self.app.state,
                    &self.app.terminal_runtimes,
                    area,
                );
            } else {
                crate::ui::compute_view_without_resizing_panes(
                    &mut self.app.state,
                    &self.app.terminal_runtimes,
                    area,
                );
            }
            self.app.full_redraw_pending = false;
            crate::render_prof::duration_since("full_render.total", full_started);
            debug!(
                cols,
                rows, resize_panes, "updated geometry with no attached clients"
            );
            return;
        }

        // Resize from the controlling client's geometry before drawing any observer.
        // Retained updates fall back here when a pane changes alternate screens.
        for (client_id, (cols, rows), cell_size, _, _) in &render_targets {
            let Some(client) = self.clients.get(client_id) else {
                continue;
            };
            if !client.is_active_shell_client() {
                continue;
            }
            let Some(tab_id) = self.shell_tab_id_for_client(*client_id) else {
                continue;
            };
            if self.tab_geometry_controllers.get(&tab_id) != Some(client_id) {
                continue;
            }
            let changed = client
                .render_state
                .last_pane_surface()
                .is_none_or(|surface| {
                    surface.panes.iter().any(|pane| {
                        let Some((workspace_index, pane_id)) =
                            self.app.parse_pane_id(&pane.pane_id)
                        else {
                            return false;
                        };
                        self.app
                            .state
                            .runtime_for_pane_in_workspace(
                                &self.app.terminal_runtimes,
                                workspace_index,
                                pane_id,
                            )
                            .is_some_and(|runtime| {
                                runtime.alternate_screen_active() != pane.alternate_screen_active
                            })
                    })
                });
            if changed {
                if let Some(target) = self.shell_target_for_client(*client_id) {
                    let area = Rect::new(0, 0, *cols, *rows);
                    let layout = crate::ui::compute_tab_surface_for(
                        &self.app.state,
                        &self.app.terminal_runtimes,
                        Some(target),
                        area,
                        false,
                        *cell_size,
                    );
                    if layout.pane_infos.iter().any(|pane| {
                        self.app
                            .state
                            .runtime_for_pane_in_workspace(
                                &self.app.terminal_runtimes,
                                target.workspace_index,
                                pane.id,
                            )
                            .is_some_and(|runtime| runtime.synchronized_output_active())
                    }) {
                        continue;
                    }
                    crate::ui::resize_tab_surface(
                        &self.app.state,
                        &self.app.terminal_runtimes,
                        target.workspace_index,
                        target.tab_index,
                        area,
                        if cell_size.is_known() {
                            *cell_size
                        } else {
                            crate::kitty_graphics::HostCellSize::default()
                        },
                    );
                }
            }
        }

        use crate::server::client_shell::{
            render_surface_text, SurfaceRenderDeferred, SurfaceRenderTarget,
        };

        let mut broken_clients: Vec<u64> = Vec::new();
        let mut shell_projection_refreshed = false;
        let mut shell_snapshot_wires = Vec::new();
        let mut shell_texts = Vec::new();
        let mut shell_clients_left = render_targets
            .iter()
            .filter(|(id, _, _, _, mode)| {
                matches!(mode, ClientConnectionMode::ClientShell)
                    && self
                        .clients
                        .get(id)
                        .is_some_and(|client| client.shell_surface_active)
            })
            .count();
        for (client_id, (cols, rows), cell_size, _is_foreground, mode) in render_targets {
            #[cfg(unix)]
            if matches!(mode, ClientConnectionMode::TerminalObserve { .. })
                && self
                    .clients
                    .get(&client_id)
                    .is_some_and(|client| client.deferred_render() != DeferredRender::None)
            {
                // The writer-drained event schedules recovery, even if pane output stops.
                continue;
            }
            let area = Rect::new(0, 0, cols, rows);
            let mut surface_parts = None;
            if let Some(client) = self.clients.get(&client_id).filter(|client| {
                matches!(mode, ClientConnectionMode::ClientShell) && client.shell_surface_active
            }) {
                shell_clients_left -= 1;
                let request = SurfaceRenderTarget {
                    target: self.shell_target_for_client(client_id),
                    area,
                    show_popup: self.shell_tab_id_for_client(client_id).as_deref()
                        == self.popup_owner_tab_id.as_deref(),
                    cell_size: if cell_size.is_known() {
                        cell_size
                    } else {
                        Default::default()
                    },
                };
                let index = shell_texts
                    .iter()
                    .position(|(key, _)| *key == request)
                    .unwrap_or_else(|| {
                        let started = crate::render_prof::timer();
                        let text = render_surface_text(
                            &self.app,
                            request,
                            false,
                            client.render_state.surface_cell_baseline(),
                        );
                        crate::render_prof::duration_since(
                            "full_render.render_tab_surface_virtual",
                            started,
                        );
                        shell_texts.push((request, text));
                        shell_texts.len() - 1
                    });
                let result = shell_texts[index]
                    .1
                    .as_ref()
                    .map_err(|err| *err)
                    .and_then(|text| {
                        text.graphics(
                            &self.app,
                            request.cell_size,
                            &client.shell_graphics_delivery,
                            client_id,
                        )
                        .map(|(graphics, delivery, sources)| (index, graphics, delivery, sources))
                    });
                match result {
                    Ok(parts) => surface_parts = Some(parts),
                    Err(reason) => {
                        if let Some(client) = self.clients.get_mut(&client_id) {
                            client.render_state.request_recompute();
                        }
                        if matches!(reason, SurfaceRenderDeferred::Changed) {
                            self.app.render_dirty.request_generic();
                        }
                        continue;
                    }
                }
            }
            let mut shell_projection_revision = 0;
            if matches!(mode, ClientConnectionMode::ClientShell) {
                let agent_view = self.app.state.agent_view_override.as_ref();
                let Some(client) = self.clients.get_mut(&client_id) else {
                    continue;
                };
                let config_diagnostic = if client.shell_uses_endpoint_keybindings {
                    self.server_config_diagnostic.as_deref()
                } else {
                    self.server_config_diagnostic_without_keybindings.as_deref()
                };
                if !shell_projection_refreshed {
                    if let Some(projection) = self.shell_projection.as_mut() {
                        projection.refresh(&self.app);
                    }
                    shell_projection_refreshed = true;
                }
                let projection = self.shell_projection.get_or_insert_with(|| {
                    crate::server::client_shell::ShellProjection::new(
                        &self.app,
                        &self.client_shell_boot_id,
                    )
                });
                match shell_state_update(
                    &self.app,
                    projection,
                    client,
                    config_diagnostic,
                    &mut shell_snapshot_wires,
                ) {
                    Ok(Some(wire)) => {
                        if !publish_shell_state(client, wire, agent_view) {
                            broken_clients.push(client_id);
                            continue;
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        warn!(client_id, err = %err, "failed to encode endpoint shell state");
                        broken_clients.push(client_id);
                        continue;
                    }
                }
                shell_projection_revision = client.shell_projection_revision;
                if !client.shell_surface_active {
                    client.clear_deferred_render();
                    continue;
                }
            }
            let frame = match mode {
                ClientConnectionMode::ClientShell => None,
                ClientConnectionMode::TerminalPending => continue,
                ClientConnectionMode::TerminalAttach { terminal_id }
                | ClientConnectionMode::TerminalObserve { terminal_id } => {
                    let Some(runtime) = self.runtime_for_terminal_id_string(&terminal_id) else {
                        self.send_to_client(
                            client_id,
                            ServerMessage::ServerShutdown {
                                reason: Some(format!(
                                    "terminal attach ended: terminal {terminal_id} not found"
                                )),
                            },
                        );
                        broken_clients.push(client_id);
                        continue;
                    };
                    let (synchronized, epoch) = runtime.synchronized_output_state();
                    if synchronized {
                        if let Some(client) = self.clients.get_mut(&client_id) {
                            client.render_state.request_recompute();
                        }
                        continue;
                    }
                    let render_started = crate::render_prof::timer();
                    let (buffer, cursor) =
                        crate::server::render_stream::render_terminal_virtual(runtime, area);
                    crate::render_prof::duration_since(
                        "full_render.render_terminal_virtual",
                        render_started,
                    );
                    let hyperlinks_started = crate::render_prof::timer();
                    let hyperlinks = runtime.visible_hyperlinks(area);
                    crate::render_prof::duration_since(
                        "full_render.visible_hyperlinks",
                        hyperlinks_started,
                    );
                    let (synchronized, after_epoch) = runtime.synchronized_output_state();
                    if synchronized || after_epoch != epoch {
                        if let Some(client) = self.clients.get_mut(&client_id) {
                            client.render_state.request_recompute();
                        }
                        if !synchronized {
                            self.app.render_dirty.request_generic();
                        }
                        continue;
                    }
                    let frame_started = crate::render_prof::timer();
                    let frame = FrameData::from_ratatui_buffer_with_hyperlinks(
                        &buffer,
                        cursor,
                        &hyperlinks,
                    );
                    crate::render_prof::duration_since("full_render.frame_build", frame_started);
                    Some(frame)
                }
            };

            if let Some((_, graphics, delivery, sources)) = &mut surface_parts {
                let new_view = self.clients.get(&client_id).is_some_and(|client| {
                    client
                        .render_state
                        .last_pane_surface()
                        .is_none_or(|last| last.projection_revision != shell_projection_revision)
                });
                if new_view {
                    self.send_text_before_large_images(client_id, graphics, delivery, sources);
                }
            }
            if surface_parts.as_ref().is_some_and(|(_, graphics, _, _)| {
                self.defer_changed_native_geometry(client_id, graphics)
            }) {
                continue;
            }
            let mut native_upload =
                surface_parts
                    .as_mut()
                    .and_then(|(_, graphics, delivery, sources)| {
                        self.prepare_native_scene(client_id, graphics, delivery, sources)
                    });
            let Some(client) = self.clients.get_mut(&client_id) else {
                continue;
            };
            let Some(writer) = client.writer.as_ref().cloned() else {
                crate::render_prof::event("full_render.writer_missing");
                continue;
            };
            let has_graphics = surface_parts.as_ref().is_some_and(|(_, graphics, _, _)| {
                !graphics.assets.is_empty()
                    || !graphics.placements.is_empty()
                    || !graphics.retained_assets.is_empty()
            });
            let mut next_shell_graphics_delivery = None;
            let mut next_surface_cells = None;
            let prepared = if let Some((index, graphics, delivery, _)) = surface_parts {
                let Ok(text) = &mut shell_texts[index].1 else {
                    unreachable!("graphics require successfully rendered cells");
                };
                next_shell_graphics_delivery = Some(delivery);
                next_surface_cells = Some(text.cells.clone());
                client.render_state.prepare_rendered_pane_surface(
                    &self.client_shell_boot_id,
                    shell_projection_revision,
                    text,
                    graphics,
                    native_upload.is_some(),
                    shell_clients_left == 0,
                )
            } else {
                client
                    .render_state
                    .prepare_frame(frame.expect("terminal attach frame"))
            };
            // No later recipient needs the borrowed grid. Release it before the
            // sender swaps metadata into its own baseline, avoiding copy-on-write.
            if shell_clients_left == 0 {
                shell_texts.clear();
            }
            let Some(mut prepared) = prepared else {
                if let Some(cells) = next_surface_cells {
                    client.render_state.set_surface_cell_cache(cells);
                }
                client.clear_deferred_render();
                crate::render_prof::event("full_render.skip_identical");
                continue;
            };
            let max = if has_graphics {
                graphics_frame_limit
            } else {
                crate::protocol::MAX_FRAME_SIZE
            };
            let mut shell_assets_deferred = false;
            let mut suppress_impossible_asset_retry = false;
            let mut stripped_assets = Vec::new();
            let mut serialized = match Self::frame_server_message_with_max(prepared.message(), max)
            {
                Ok(frame) => frame,
                Err(protocol::FramingError::Oversized { claimed, max }) if has_graphics => {
                    warn!(
                        client_id,
                        claimed, max, "trimming inline graphics assets from oversized pane surface"
                    );
                    let framed = loop {
                        let Some(key) = prepared.pop_pane_surface_asset() else {
                            break None;
                        };
                        stripped_assets.push(key);
                        match Self::frame_server_message_with_max(prepared.message(), max) {
                            Ok(framed) => break Some(framed),
                            Err(protocol::FramingError::Oversized { .. }) => {}
                            Err(err) => {
                                warn!(client_id, err = %err, "failed to serialize trimmed pane surface");
                                broken_clients.push(client_id);
                                break None;
                            }
                        }
                    };
                    let Some(framed) = framed else {
                        if stripped_assets.is_empty() && prepared.has_queued_surface_assets() {
                            // Delta/reuse owns an encoded payload that cannot be trimmed in
                            // place. Drop its baseline so the bounded full-surface path runs next.
                            client.render_state.request_repaint();
                            client.defer_full_render();
                        } else {
                            crate::render_prof::event("full_render.serialize_oversized");
                        }
                        continue;
                    };
                    let made_progress =
                        native_upload.is_some() || prepared.has_queued_surface_assets();
                    if let Some(delivery) = next_shell_graphics_delivery.as_mut() {
                        for key in &stripped_assets {
                            delivery.forget_asset(key);
                        }
                        shell_assets_deferred = made_progress && !stripped_assets.is_empty();
                    }
                    if let (Some((pending, _)), Some(delivery)) = (
                        native_upload.as_mut(),
                        next_shell_graphics_delivery.as_ref(),
                    ) {
                        pending.defer_inline_delivery(delivery);
                    }
                    if !made_progress {
                        // Keep the asset absent from the delivery cache, but do not spin on
                        // an identical frame when no payload can fit beside its metadata.
                        suppress_impossible_asset_retry = true;
                        warn!(
                            client_id,
                            "inline graphics asset cannot fit in a graphics frame; waiting for a later scene change"
                        );
                    }
                    framed
                }
                Err(protocol::FramingError::Oversized { claimed, max }) => {
                    warn!(
                        client_id,
                        claimed, max, "skipping oversized frame for client"
                    );
                    crate::render_prof::event("full_render.serialize_oversized");
                    continue;
                }
                Err(err) => {
                    warn!(client_id, err = %err, "failed to serialize frame");
                    broken_clients.push(client_id);
                    crate::render_prof::event("full_render.serialize_error");
                    continue;
                }
            };
            let shell_graphics_pending = !suppress_impossible_asset_retry
                && next_shell_graphics_delivery
                    .as_ref()
                    .is_some_and(crate::kitty_graphics::surface::DeliveryCache::has_pending);
            if let Some((_, message)) = &native_upload {
                let Ok(file_frame) =
                    Self::frame_server_message_with_max(message, MAX_GRAPHICS_FRAME_SIZE)
                else {
                    client.defer_full_render();
                    continue;
                };
                serialized.extend_from_slice(&file_frame);
            }
            let send = if native_upload.is_some() || self.native_graphics.is_pending(client_id) {
                writer.render.send_ordered(serialized)
            } else {
                writer.render.try_send(serialized)
            };
            match send {
                Ok(()) => {
                    if let Some((graphics, inline_assets)) = prepared.queued_surface_graphics() {
                        self.native_graphics
                            .commit_scene(client_id, graphics, inline_assets);
                    }
                    if let Some((pending, _)) = native_upload {
                        self.native_graphics.commit(client_id, pending);
                    }
                    if let Some(delivery) = next_shell_graphics_delivery {
                        client.shell_graphics_delivery = delivery;
                    }
                    client.render_state.commit_sent_frame(prepared);
                    if let Some(cells) = next_surface_cells {
                        client.render_state.set_surface_cell_cache(cells);
                    }
                    if shell_graphics_pending || shell_assets_deferred {
                        client.defer_full_render();
                    } else {
                        client.clear_deferred_render();
                    }
                    crate::render_prof::event("full_render.sent");
                }
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    client.defer_full_render();
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    broken_clients.push(client_id);
                }
            }
        }

        if !broken_clients.is_empty() {
            for client_id in broken_clients {
                self.remove_client_and_resize_if_needed(client_id);
            }
        }

        let (cols, rows) = self.effective_size;
        // Full-frame recovery is tracked per connection. A slow client must not
        // keep responsive peers on the global full-render path while it waits
        // for its render slot to drain.
        self.app.full_redraw_pending = false;
        crate::render_prof::duration_since("full_render.total", full_started);
        debug!(cols, rows, foreground_client_id = ?self.foreground_client_id, "rendered virtual frame(s)");
    }
}
