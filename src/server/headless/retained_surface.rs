use super::*;
use crate::protocol::surface_scroll::{self, SurfaceScroll};
use crate::server::client_shell::ShiftedPaneStamp;
use crate::server::render_stream::is_wide_symbol;

fn rect_fits_frame(rect: protocol::SurfaceRect, frame: &FrameData) -> bool {
    rect.x
        .checked_add(rect.width)
        .is_some_and(|right| right <= frame.width)
        && rect
            .y
            .checked_add(rect.height)
            .is_some_and(|bottom| bottom <= frame.height)
}

type PatchRows = [(u16, Vec<protocol::CellData>)];

/// Points the patch's links at the targets the client already holds. A row patch cannot
/// add targets, so an unknown one returns `None` and needs a complete surface.
fn retarget_hyperlinks<'a>(
    frame: &FrameData,
    patch: &'a crate::pane::TerminalDirtyPatch,
) -> Option<std::borrow::Cow<'a, PatchRows>> {
    if frame.hyperlinks.starts_with(&patch.hyperlinks) {
        return Some(patch.rows.as_slice().into());
    }
    let targets = patch
        .hyperlinks
        .iter()
        .map(|uri| {
            let index = frame.hyperlinks.iter().position(|known| known == uri)?;
            u32::try_from(index).ok()
        })
        .collect::<Option<Vec<_>>>()?;
    let mut rows = patch.rows.clone();
    for cell in rows.iter_mut().flat_map(|(_, cells)| cells) {
        cell.hyperlink = cell.hyperlink.map(|index| targets[index as usize]);
    }
    Some(rows.into())
}

fn surface_row(frame: &FrameData, x: u16, y: u16, width: u16) -> Option<&[protocol::CellData]> {
    let start = usize::from(y) * usize::from(frame.width) + usize::from(x);
    frame.cells.get(start..start + usize::from(width))
}

// Mirror drop_unpresented_cells. Ratatui may present an emoji variant's spacer,
// but otherwise resets the covered cell (including its style). A wide final
// cell can change the neighboring pane, scrollbar, or next physical row.
fn normalize_viewport_row(cells: &mut [protocol::CellData]) -> Option<()> {
    let mut covered = false;
    let mut presents_covered = false;
    for cell in cells {
        let wide = is_wide_symbol(cell.symbol.as_str());
        let presented = !cell.skip && !covered;
        let next_presents_covered = presented && wide && cell.symbol.as_str().contains('\u{fe0f}');
        if cell.skip || (covered && !presents_covered) {
            let link = cell.hyperlink.filter(|_| cell.symbol.as_str() == " ");
            *cell = protocol::CellData::from_ratatui_cell(&ratatui::buffer::Cell::EMPTY);
            cell.hyperlink = link;
        }
        covered = wide;
        presents_covered = next_presents_covered;
    }
    (!covered).then_some(())
}

fn exposed_rows(
    scroll: SurfaceScroll,
    dirty_rows: &PatchRows,
    output: &mut Vec<protocol::PaneSurfacePatchRow>,
) -> Option<()> {
    let area = scroll.rect;
    let distance = scroll.shift.unsigned_abs();
    let start = if scroll.shift > 0 {
        area.height.checked_sub(distance)?
    } else {
        0
    };
    for y in start..start + distance {
        let index = dirty_rows.binary_search_by_key(&y, |(row, _)| *row).ok()?;
        let mut cells = dirty_rows[index].1.get(..usize::from(area.width))?.to_vec();
        normalize_viewport_row(&mut cells)?;
        output.push(protocol::PaneSurfacePatchRow {
            x: area.x,
            y: area.y.checked_add(y)?,
            cells,
        });
    }
    Some(())
}

/// Patches cannot change the shared hyperlink table. Confirm that a moved
/// viewport still discovers the same targets in the same order as a full render.
fn keeps_hyperlink_table(
    frame: &FrameData,
    rows: &mut [protocol::PaneSurfacePatchRow],
    scrolls: &[SurfaceScroll],
) -> Option<()> {
    if frame.hyperlinks.is_empty() {
        return Some(());
    }
    rows.sort_unstable_by_key(|row| (row.y, row.x));
    let mut patches = rows.iter().peekable();
    let mut next_uri = 0usize;
    for y in 0..frame.height {
        let current = surface_row(frame, 0, y, frame.width)?;
        let mut x = 0;
        while x < frame.width {
            let cell = if let Some(&row) = patches.peek().filter(|row| row.y == y && row.x == x) {
                patches.next();
                x += u16::try_from(row.cells.len()).ok()?;
                row.cells.as_slice()
            } else if let Some(scroll) = scrolls.iter().find(|scroll| {
                let rect = scroll.rect;
                x >= rect.x && x - rect.x < rect.width && y >= rect.y && y - rect.y < rect.height
            }) {
                let source = u16::try_from(i32::from(y) + i32::from(scroll.shift)).ok()?;
                let end = scroll.rect.x + scroll.rect.width;
                let cells = surface_row(frame, x, source, end - x)?;
                x = end;
                cells
            } else {
                let start = usize::from(x);
                x += 1;
                &current[start..start + 1]
            };
            for uri in cell.iter().filter_map(|cell| cell.hyperlink) {
                let uri = uri as usize;
                if uri > next_uri {
                    return None;
                }
                if uri == next_uri {
                    next_uri += 1;
                    if next_uri == frame.hyperlinks.len() {
                        return Some(());
                    }
                }
            }
        }
    }
    None
}

fn changed_rows(
    frame: &FrameData,
    area: protocol::SurfaceRect,
    dirty_rows: &PatchRows,
    viewport_moved: bool,
) -> Option<Vec<protocol::PaneSurfacePatchRow>> {
    if !rect_fits_frame(area, frame) {
        return None;
    }
    let mut rows = Vec::new();
    for (local_y, cells) in dirty_rows {
        if *local_y >= area.height {
            continue;
        }
        let width = usize::from(area.width);
        if cells.len() < width {
            return None;
        }
        let y = area.y + *local_y;
        let existing = surface_row(frame, area.x, y, area.width)?;
        let mut desired = &cells[..width];
        let mut normalized;
        if viewport_moved {
            let wide = |cell: &protocol::CellData| is_wide_symbol(cell.symbol.as_str());
            let start = usize::from(y) * usize::from(frame.width) + usize::from(area.x);
            if existing.last().is_some_and(wide)
                || start.checked_sub(1).is_some_and(|i| wide(&frame.cells[i]))
            {
                return None;
            }
            if desired.iter().any(wide) {
                normalized = desired.to_vec();
                normalize_viewport_row(&mut normalized)?;
                desired = &normalized;
            }
        }
        let mut offset = 0;
        while offset < width {
            if existing[offset] == desired[offset] {
                offset += 1;
                continue;
            }
            let start = offset;
            offset += 1;
            while offset < width && existing[offset] != desired[offset] {
                offset += 1;
            }
            // Include the following cell so a wide-to-narrow (or
            // narrow-to-wide) transition repaints content covered by the old
            // grapheme width even when that logical neighbor is unchanged.
            let end = offset.saturating_add(1).min(width);
            rows.push(protocol::PaneSurfacePatchRow {
                x: area.x.checked_add(u16::try_from(start).ok()?)?,
                y,
                cells: desired[start..end].to_vec(),
            });
            offset = end;
        }
    }
    Some(rows)
}

fn viewport_scroll_rect(
    mut area: protocol::SurfaceRect,
    metrics: crate::pane::ScrollMetrics,
) -> Option<protocol::SurfaceRect> {
    // Larger observers have a fixed blank tail underneath the terminal grid.
    area.height = area.height.min(u16::try_from(metrics.viewport_rows).ok()?);
    Some(area)
}

fn surface_scroll_metrics(
    metrics: crate::pane::ScrollMetrics,
) -> protocol::PaneSurfaceScrollMetrics {
    protocol::PaneSurfaceScrollMetrics {
        offset_from_bottom: metrics.offset_from_bottom as u64,
        max_offset_from_bottom: metrics.max_offset_from_bottom as u64,
        viewport_rows: metrics.viewport_rows as u64,
    }
}

fn retained_scrollbar_patch(
    app: &app::App,
    frame: &FrameData,
    pane: &mut protocol::PaneSurfacePane,
    alternate_screen_active: bool,
    metrics: Option<crate::pane::ScrollMetrics>,
) -> Option<Vec<protocol::PaneSurfacePatchRow>> {
    let show_scrollbar = metrics.is_some_and(|metrics| metrics.max_offset_from_bottom > 0)
        && app.state.pane_scrollbars
        && !alternate_screen_active;
    let next_rect = if !show_scrollbar {
        None
    } else if let Some(rect) = pane.scrollbar_rect {
        Some(rect)
    } else if pane.inner_rect.width < 4 {
        None
    } else {
        let rect = protocol::SurfaceRect {
            x: pane.inner_rect.x.checked_add(pane.inner_rect.width)?,
            y: pane.inner_rect.y,
            width: 1,
            height: pane.inner_rect.height,
        };
        if rect_fits_frame(rect, frame)
            && rect.x >= pane.rect.x
            && rect.x < pane.rect.x.saturating_add(pane.rect.width)
        {
            // At this width the unoccupied cell could be a border instead of a gutter.
            if pane.inner_rect.width == 4 {
                return None;
            }
            Some(rect)
        } else {
            None
        }
    };
    let patch_rect = next_rect.or(pane.scrollbar_rect);
    pane.scrollbar_rect = next_rect;
    let Some(rect) = patch_rect else {
        return Some(Vec::new());
    };
    if !rect_fits_frame(rect, frame) {
        return None;
    }

    let track = Rect::new(0, 0, 1, rect.height);
    let mut buffer = ratatui::buffer::Buffer::empty(track);
    if let (Some(metrics), Some(_)) = (metrics, next_rect) {
        crate::ui::render_pane_scrollbar_buffer(
            &mut buffer,
            metrics,
            track,
            &app.state.palette,
            pane.focused,
        );
    }
    let mut rows = Vec::new();
    for (y, cell) in (rect.y..).zip(&buffer.content) {
        let index = usize::from(y) * usize::from(frame.width) + usize::from(rect.x);
        let cell = protocol::CellData::from_ratatui_cell(cell);
        if *frame.cells.get(index)? != cell {
            rows.push(protocol::PaneSurfacePatchRow {
                x: rect.x,
                y,
                cells: vec![cell],
            });
        }
    }
    Some(rows)
}

fn retained_cursor(
    app: &app::App,
    panes: &[protocol::PaneSurfacePane],
) -> Option<protocol::CursorState> {
    let pane = panes.iter().find(|pane| pane.focused)?;
    let (workspace_index, pane_id) = app.parse_pane_id(&pane.pane_id)?;
    if !app.state.pane_exposes_host_cursor(workspace_index, pane_id) {
        return None;
    }
    let runtime = app.state.runtime_for_pane_in_workspace(
        &app.terminal_runtimes,
        workspace_index,
        pane_id,
    )?;
    if runtime.synchronized_output_active() {
        return None;
    }
    let area = Rect::new(
        pane.inner_rect.x,
        pane.inner_rect.y,
        pane.inner_rect.width,
        pane.inner_rect.height,
    );
    runtime
        .cursor_state(area, true)
        .map(|cursor| protocol::CursorState {
            x: cursor.x,
            y: cursor.y,
            visible: cursor.visible && !crate::ui::pane_is_scrolled_back(runtime),
            shape: cursor.shape,
        })
}

struct RetainedRecipient<'a> {
    client_id: u64,
    surface: &'a protocol::PaneSurfaceFrame,
}

struct CollectedPanePatch {
    source: crate::layout::PaneId,
    pane_id: String,
    patch: crate::pane::TerminalDirtyPatch,
    viewport_shift: Option<crate::pane::TerminalViewportShift>,
    content_revision: u64,
    scroll_metrics: Option<crate::pane::ScrollMetrics>,
    mouse_reporting: bool,
    sgr_pixel_mouse: bool,
    alternate_screen_active: bool,
    graphics_may_have_placements: bool,
}

struct RetainedRecipientUpdate {
    client_id: u64,
    patch: protocol::PaneSurfacePatch,
    scrolls: Vec<SurfaceScroll>,
    shifted: Vec<ShiftedPaneStamp>,
    graphics: Option<(
        protocol::SurfaceGraphicsScene,
        crate::kitty_graphics::surface::DeliveryCache,
        crate::kitty_graphics::surface::SourceFiles,
    )>,
}

fn has_synchronized_pane(app: &app::App, surface: &protocol::PaneSurfaceFrame) -> bool {
    surface.panes.iter().any(|pane| {
        app.parse_pane_id(&pane.pane_id)
            .and_then(|(workspace_index, pane_id)| {
                app.state.runtime_for_pane_in_workspace(
                    &app.terminal_runtimes,
                    workspace_index,
                    pane_id,
                )
            })
            .is_some_and(|runtime| runtime.synchronized_output_active())
    })
}

impl HeadlessServer {
    /// Applies terminal dirty rows to the committed origin-relative pane surface.
    /// Any presentation or geometry uncertainty falls back to the complete renderer.
    pub(super) fn render_retained_pane_surface_and_stream(
        &mut self,
        pty_sources: &HashSet<crate::layout::PaneId>,
    ) -> bool {
        crate::render_prof::event("retained_surface.attempt");
        let started = crate::render_prof::timer();
        macro_rules! fallback {
            ($reason:literal) => {{
                crate::render_prof::event(concat!("retained_surface.fallback.", $reason));
                crate::render_prof::duration_since("retained_surface.total", started);
                return false;
            }};
        }
        macro_rules! success {
            ($reason:literal) => {{
                crate::render_prof::event("retained_surface.success");
                crate::render_prof::event(concat!("retained_surface.success.", $reason));
                crate::render_prof::duration_since("retained_surface.total", started);
                return true;
            }};
        }

        if pty_sources.is_empty()
            || self.app.full_redraw_pending
            || self.app.state.popup_pane.is_some()
            || self.app.state.reveal_hidden_cursor_for_cjk_ime
        {
            fallback!("unsafe_state");
        }
        let mut targets = render_targets(&self.clients, self.foreground_client_id);
        targets.retain(|(client_id, _, _, _, mode)| {
            !matches!(mode, ClientConnectionMode::ClientShell)
                || self
                    .clients
                    .get(client_id)
                    .is_some_and(|client| client.shell_surface_active)
        });
        if targets.is_empty() {
            success!("no_active_surface");
        }
        if targets
            .iter()
            .any(|target| !matches!(target.4, ClientConnectionMode::ClientShell))
        {
            fallback!("non_shell_target");
        }

        let mut recipients = Vec::with_capacity(targets.len());
        for (client_id, (cols, rows), _, _, _) in &targets {
            let Some(client) = self.clients.get(client_id) else {
                fallback!("client_missing");
            };
            if client.deferred_render() != DeferredRender::None {
                crate::render_prof::event("retained_surface.recipient_deferred");
                continue;
            }
            if client.render_state.requires_recompute() {
                fallback!("recompute_pending");
            }
            let Some(surface) = client.render_state.last_pane_surface() else {
                fallback!("no_baseline");
            };
            if surface.boot_id != self.client_shell_boot_id
                || surface.projection_revision != client.shell_projection_revision
                || surface.frame.width != *cols
                || surface.frame.height != *rows
                || surface.popup.is_some()
                || !surface.graphics.assets.is_empty()
                || !surface.frame.graphics.is_empty()
            {
                fallback!("baseline_mismatch");
            }
            if has_synchronized_pane(&self.app, surface) {
                fallback!("synchronized_visible");
            }
            recipients.push(RetainedRecipient {
                client_id: *client_id,
                surface,
            });
        }
        if recipients.is_empty() {
            success!("all_recipients_deferred");
        }

        let mut collected = Vec::with_capacity(pty_sources.len());
        for source in pty_sources {
            let mut public_pane_id = None;
            let mut committed_viewport = None;
            let mut width = 0u16;
            let mut height = 0u16;
            for recipient in &recipients {
                let Some(pane) = recipient.surface.panes.iter().find(|pane| {
                    self.app
                        .parse_pane_id(&pane.pane_id)
                        .is_some_and(|(_, pane_id)| pane_id == *source)
                }) else {
                    continue;
                };
                public_pane_id.get_or_insert_with(|| pane.pane_id.clone());
                let viewport = (
                    pane.content_revision,
                    pane.scroll.map(|metrics| metrics.offset_from_bottom),
                );
                if *committed_viewport.get_or_insert(viewport) != viewport {
                    fallback!("inconsistent_viewport");
                }
                width = width.max(pane.inner_rect.width);
                height = height.max(pane.inner_rect.height);
            }
            let Some(public_pane_id) = public_pane_id else {
                continue;
            };
            let Some((workspace_index, pane_id)) = self.app.parse_pane_id(&public_pane_id) else {
                fallback!("pane_missing");
            };
            let Some(runtime) = self.app.state.runtime_for_pane_in_workspace(
                &self.app.terminal_runtimes,
                workspace_index,
                pane_id,
            ) else {
                fallback!("runtime_missing");
            };
            let mut heights = Vec::new();
            let scroll = self
                .retained_viewport_baseline(
                    &recipients,
                    *source,
                    &public_pane_id,
                    runtime,
                    &mut heights,
                )
                .map(|(revision, generation, from)| {
                    (
                        revision,
                        crate::pane::TerminalScrollRequest {
                            generation,
                            from,
                            heights: &heights,
                        },
                    )
                });
            let Some(snapshot) =
                runtime.collect_dirty_patch_for_scroll(width, height, scroll, committed_viewport)
            else {
                fallback!("terminal_snapshot");
            };
            let patch = match snapshot.patch {
                crate::pane::TerminalDirtyPatchOutcome::Clean => {
                    crate::render_prof::event("retained_surface.pane_clean");
                    crate::pane::TerminalDirtyPatch {
                        rows: Vec::new(),
                        hyperlinks: Vec::new(),
                    }
                }
                crate::pane::TerminalDirtyPatchOutcome::Patch(patch) => patch,
                crate::pane::TerminalDirtyPatchOutcome::Fallback => {
                    fallback!("terminal_patch");
                }
            };
            collected.push(CollectedPanePatch {
                source: *source,
                pane_id: public_pane_id,
                patch,
                viewport_shift: snapshot.viewport_shift,
                content_revision: snapshot.content_revision,
                scroll_metrics: snapshot.scroll_metrics,
                mouse_reporting: snapshot.mouse_reporting,
                sgr_pixel_mouse: snapshot.sgr_pixel_mouse,
                alternate_screen_active: snapshot.alternate_screen_active,
                graphics_may_have_placements: snapshot.graphics_may_have_placements,
            });
        }

        let has_viewport_shift = collected.iter().any(|pane| pane.viewport_shift.is_some());
        let mut updates = Vec::with_capacity(recipients.len());
        for recipient in &recipients {
            let client_id = recipient.client_id;
            let surface = recipient.surface;
            let mut panes = surface.panes.clone();
            let projection_revision = surface.projection_revision;
            let base_surface_revision = surface.surface_revision;
            let mut changed_panes = Vec::with_capacity(collected.len());
            let mut patch_rows = Vec::new();
            let mut scrolls = Vec::new();
            let mut shifted = Vec::new();
            let mut viewport_changed = false;
            let mut metadata_changed = false;
            let mut refresh_graphics = !surface.graphics.placements.is_empty()
                || !surface.graphics.retained_assets.is_empty();
            for collected_pane in &collected {
                let Some(pane) = panes
                    .iter_mut()
                    .find(|pane| pane.pane_id == collected_pane.pane_id)
                else {
                    continue;
                };
                // Alternate-screen transitions change whether the pane reserves
                // a scrollbar gutter. Recompute layout and resize the runtime
                // through the complete renderer before retaining further rows.
                if pane.alternate_screen_active != collected_pane.alternate_screen_active {
                    fallback!("alternate_screen_geometry");
                }
                let Some(dirty_rows) = retarget_hyperlinks(&surface.frame, &collected_pane.patch)
                else {
                    fallback!("new_hyperlink");
                };
                refresh_graphics |= collected_pane.graphics_may_have_placements;
                let previous_pane = pane.clone();
                let scroll = collected_pane.scroll_metrics.map(surface_scroll_metrics);
                let viewport_moved = pane.scroll.map(|metrics| metrics.offset_from_bottom)
                    != scroll.map(|metrics| metrics.offset_from_bottom);
                let scrolled_back = scroll.is_some_and(|metrics| metrics.offset_from_bottom > 0);
                viewport_changed |= viewport_moved || scrolled_back;
                if let Some(shift) = collected_pane.viewport_shift {
                    let Some(metrics) = collected_pane.scroll_metrics else {
                        fallback!("scroll_metrics");
                    };
                    let Some(rect) = viewport_scroll_rect(pane.inner_rect, metrics) else {
                        fallback!("scroll_geometry");
                    };
                    let scroll = SurfaceScroll {
                        rect,
                        shift: shift.shift,
                    };
                    if exposed_rows(scroll, &dirty_rows, &mut patch_rows).is_none() {
                        fallback!("scroll_edge");
                    }
                    scrolls.push(scroll);
                    shifted.push(ShiftedPaneStamp {
                        id: collected_pane.source,
                        scroll: metrics,
                        generation: shift.generation,
                    });
                } else {
                    let normalize = viewport_moved || scrolled_back || has_viewport_shift;
                    let Some(rows) =
                        changed_rows(&surface.frame, pane.inner_rect, &dirty_rows, normalize)
                    else {
                        fallback!("invalid_patch");
                    };
                    patch_rows.extend(rows);
                }
                let Some(scrollbar_rows) = retained_scrollbar_patch(
                    &self.app,
                    &surface.frame,
                    pane,
                    collected_pane.alternate_screen_active,
                    collected_pane.scroll_metrics,
                ) else {
                    fallback!("scrollbar_patch");
                };
                patch_rows.extend(scrollbar_rows);
                pane.content_revision = collected_pane.content_revision;
                pane.mouse_reporting = collected_pane.mouse_reporting;
                pane.sgr_pixel_mouse = collected_pane.sgr_pixel_mouse;
                pane.alternate_screen_active = collected_pane.alternate_screen_active;
                pane.scroll = scroll;
                metadata_changed |= *pane != previous_pane;
                changed_panes.push(pane.clone());
            }

            if !scrolls.is_empty()
                && (refresh_graphics
                    || !surface_scroll::known_scrolls_fit(&surface.frame, &scrolls))
            {
                fallback!("scroll_geometry");
            }
            if viewport_changed
                && keeps_hyperlink_table(&surface.frame, &mut patch_rows, &scrolls).is_none()
            {
                fallback!("scroll_hyperlink_order");
            }
            let cursor = retained_cursor(&self.app, &panes);
            let cursor_changed = cursor != surface.frame.cursor;
            let patch = protocol::PaneSurfacePatch {
                boot_id: self.client_shell_boot_id.clone(),
                projection_revision,
                base_surface_revision,
                surface_revision: 0,
                rows: patch_rows,
                panes: changed_panes,
                cursor,
            };
            let mut graphics_changed = false;
            let graphics = if refresh_graphics {
                let Some(target) = self.shell_target_for_client(client_id) else {
                    fallback!("graphics_target");
                };
                let client = &self.clients[&client_id];
                let Some((graphics, delivery, sources)) =
                    crate::server::client_shell_graphics::collect_retained(
                        &self.app,
                        &panes,
                        target,
                        client.cell_size,
                        &client.shell_graphics_delivery,
                        client_id,
                    )
                else {
                    fallback!("graphics_geometry");
                };
                graphics_changed = graphics != surface.graphics;
                Some((graphics, delivery, sources))
            } else {
                None
            };
            if patch.rows.is_empty() && !cursor_changed && !metadata_changed && !graphics_changed {
                continue;
            }
            updates.push(RetainedRecipientUpdate {
                client_id,
                patch,
                scrolls,
                shifted,
                graphics,
            });
        }
        if updates.is_empty() {
            success!("unchanged");
        }
        if recipients
            .iter()
            .any(|recipient| has_synchronized_pane(&self.app, recipient.surface))
        {
            fallback!("synchronized_during_patch");
        }

        if has_viewport_shift
            && collected.iter().any(|pane| {
                pane.viewport_shift.is_some()
                    && self
                        .app
                        .parse_pane_id(&pane.pane_id)
                        .and_then(|(workspace, id)| {
                            self.app.state.runtime_for_pane_in_workspace(
                                &self.app.terminal_runtimes,
                                workspace,
                                id,
                            )
                        })
                        .is_none_or(|runtime| runtime.content_seq() != pane.content_revision)
            })
        {
            fallback!("output_during_scroll");
        }

        let mut sent = 0u64;
        let mut deferred = 0u64;
        let mut disconnected = Vec::new();
        for update in updates {
            let RetainedRecipientUpdate {
                client_id,
                patch,
                scrolls,
                shifted,
                mut graphics,
            } = update;
            if let Some((scene, delivery, sources)) = &mut graphics {
                if !patch.rows.is_empty() {
                    self.send_text_before_large_images(client_id, scene, delivery, sources);
                }
            }
            if graphics
                .as_ref()
                .is_some_and(|(scene, _, _)| self.defer_changed_native_geometry(client_id, scene))
            {
                deferred += 1;
                continue;
            }
            let native_upload = graphics.as_mut().and_then(|(scene, delivery, sources)| {
                self.prepare_native_scene(client_id, scene, delivery, sources)
            });
            let Some(client) = self.clients.get_mut(&client_id) else {
                continue;
            };
            let Some(writer) = client.writer.as_ref().cloned() else {
                client.defer_full_render();
                deferred += 1;
                continue;
            };
            // The published row patch cannot carry images, and published clients drop theirs
            // when a patch arrives under an overlay. Reuse the retained text/layout
            // in a graphics-capable surface message rather than invoking the full renderer.
            let known_scroll = !scrolls.is_empty();
            let (prepared, graphics_delivery) = if let Some((scene, delivery, _)) = graphics {
                (
                    client.render_state.prepare_pane_surface_update(
                        patch,
                        scene,
                        native_upload.is_some(),
                    ),
                    Some(delivery),
                )
            } else {
                (
                    client
                        .render_state
                        .prepare_pane_surface_patch(patch, scrolls, shifted),
                    None,
                )
            };
            let Some(prepared) = prepared else {
                client.defer_full_render();
                deferred += 1;
                continue;
            };
            let max_frame_size = if graphics_delivery.is_some() {
                MAX_GRAPHICS_FRAME_SIZE
            } else {
                protocol::MAX_FRAME_SIZE
            };
            let mut serialized =
                match Self::frame_server_message_with_max(prepared.message(), max_frame_size) {
                    Ok(serialized) => serialized,
                    Err(error) => {
                        warn!(
                            client_id,
                            %error,
                            "failed to serialize retained pane surface patch"
                        );
                        // A delta may own an encoded graphics payload that cannot be
                        // trimmed in place. Force the bounded full-surface recovery path.
                        if !known_scroll {
                            client.render_state.request_repaint();
                        }
                        client.defer_full_render();
                        deferred += 1;
                        continue;
                    }
                };
            if let Some((_, message)) = &native_upload {
                let Ok(file_frame) =
                    Self::frame_server_message_with_max(message, MAX_GRAPHICS_FRAME_SIZE)
                else {
                    client.defer_full_render();
                    deferred += 1;
                    continue;
                };
                serialized.extend_from_slice(&file_frame);
            }
            crate::render_prof::counter("retained_surface.bytes", serialized.len() as u64);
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
                    let graphics_pending = graphics_delivery
                        .as_ref()
                        .is_some_and(crate::kitty_graphics::surface::DeliveryCache::has_pending);
                    if let Some(delivery) = graphics_delivery {
                        client.shell_graphics_delivery = delivery;
                    }
                    if graphics_pending {
                        client.defer_full_render();
                    } else {
                        client.clear_deferred_render();
                    }
                    client.render_state.commit_sent_frame(prepared);
                    sent += 1;
                }
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    client.defer_full_render();
                    deferred += 1;
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    disconnected.push(client_id);
                }
            }
        }
        for client_id in disconnected {
            self.remove_client_and_resize_if_needed(client_id);
        }
        crate::render_prof::counter("retained_surface.recipients.sent", sent);
        crate::render_prof::counter("retained_surface.recipients.deferred", deferred);
        if sent > 0 {
            success!("sent");
        }
        success!("recovery_queued");
    }

    fn retained_viewport_baseline(
        &self,
        recipients: &[RetainedRecipient<'_>],
        source: crate::layout::PaneId,
        pane_id: &str,
        runtime: &crate::terminal::TerminalRuntime,
        heights: &mut Vec<u16>,
    ) -> Option<(u64, u64, crate::pane::ScrollMetrics)> {
        let revision = runtime.content_seq();
        let mut baseline = None;
        let mut epoch = None;
        for recipient in recipients {
            let Some(pane) = recipient
                .surface
                .panes
                .iter()
                .find(|pane| pane.pane_id == pane_id)
            else {
                continue;
            };
            // Do not sample extra VT state for ordinary PTY output.
            if pane.content_revision != revision
                || !recipient.surface.graphics.placements.is_empty()
                || !recipient.surface.graphics.retained_assets.is_empty()
            {
                return None;
            }
            let (synchronized, epoch) =
                *epoch.get_or_insert_with(|| runtime.synchronized_output_state());
            if synchronized {
                return None;
            }
            let (_, cells) = self
                .clients
                .get(&recipient.client_id)?
                .render_state
                .surface_cell_baseline()?;
            let (generation, from) =
                cells.viewport_baseline(source, runtime, pane.inner_rect, revision, epoch)?;
            let marker = (revision, generation, from);
            if *baseline.get_or_insert(marker) != marker
                || pane.scroll? != surface_scroll_metrics(from)
            {
                return None;
            }
            let height = viewport_scroll_rect(pane.inner_rect, from)?.height;
            if !heights.contains(&height) {
                heights.push(height);
            }
        }
        baseline
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(symbol: &str) -> protocol::CellData {
        protocol::CellData {
            symbol: symbol.into(),
            fg: 0,
            bg: 0,
            modifier: 0,
            skip: false,
            hyperlink: None,
        }
    }

    #[test]
    fn retained_rows_send_only_changed_cell_spans() {
        let frame = FrameData {
            width: 6,
            height: 2,
            cells: vec![cell(" "); 12],
            cursor: None,
            hyperlinks: Vec::new(),
            graphics: Vec::new(),
        };
        let patch = crate::pane::TerminalDirtyPatch {
            rows: vec![(0, vec![cell(" "), cell("x"), cell("y"), cell(" ")])],
            hyperlinks: Vec::new(),
        };

        let rows = changed_rows(
            &frame,
            protocol::SurfaceRect {
                x: 1,
                y: 1,
                width: 4,
                height: 1,
            },
            &patch.rows,
            false,
        )
        .expect("valid patch");

        assert_eq!(
            rows,
            vec![protocol::PaneSurfacePatchRow {
                x: 2,
                y: 1,
                cells: vec![cell("x"), cell("y"), cell(" ")],
            }]
        );
        assert_eq!(frame.cells, vec![cell(" "); 12], "planning must not commit");
    }

    #[test]
    fn retained_rows_include_the_cell_after_a_width_transition() {
        let frame = FrameData {
            width: 3,
            height: 1,
            cells: vec![cell("界"), cell("z"), cell("q")],
            cursor: None,
            hyperlinks: Vec::new(),
            graphics: Vec::new(),
        };
        let patch = crate::pane::TerminalDirtyPatch {
            rows: vec![(0, vec![cell("x"), cell("z"), cell("q")])],
            hyperlinks: Vec::new(),
        };

        let rows = changed_rows(
            &frame,
            protocol::SurfaceRect {
                x: 0,
                y: 0,
                width: 3,
                height: 1,
            },
            &patch.rows,
            false,
        )
        .expect("valid patch");

        assert_eq!(
            rows,
            vec![protocol::PaneSurfacePatchRow {
                x: 0,
                y: 0,
                cells: vec![cell("x"), cell("z")],
            }]
        );
    }

    #[test]
    fn retained_rows_omit_unchanged_full_dirty_rows() {
        let frame = FrameData {
            width: 4,
            height: 2,
            cells: vec![cell(" "); 8],
            cursor: None,
            hyperlinks: Vec::new(),
            graphics: Vec::new(),
        };
        let patch = crate::pane::TerminalDirtyPatch {
            rows: vec![(0, vec![cell(" "); 4]), (1, vec![cell(" "); 4])],
            hyperlinks: Vec::new(),
        };

        let rows = changed_rows(
            &frame,
            protocol::SurfaceRect {
                x: 0,
                y: 0,
                width: 4,
                height: 2,
            },
            &patch.rows,
            false,
        )
        .expect("valid patch");

        assert!(rows.is_empty());
    }
}
