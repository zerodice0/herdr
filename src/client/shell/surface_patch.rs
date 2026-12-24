use super::decoration::{push_cell, DecorationStyles};
use super::*;
use crate::protocol::{CellData, ClientShellPopupSurface, PaneSurfacePane};

#[cfg_attr(test, derive(Clone))]
pub(crate) struct ClientComposedSurfacePatch {
    pub(crate) rows: Vec<crate::protocol::PaneSurfacePatchRow>,
    pub(crate) cursor: Option<crate::protocol::CursorState>,
}

pub(crate) enum ClientPaneSurfacePatchOutcome {
    Rejected,
    Applied(Option<ClientComposedSurfacePatch>),
}

pub(super) fn uncovered_tail(old: &CellData, next: &CellData) -> usize {
    if old.symbol == next.symbol || (old.symbol.is_ascii() && old.symbol.len() <= 1) {
        return 0;
    }
    use crate::protocol::render_ansi::cell_width;
    let before = cell_width(old);
    if before > cell_width(next) {
        before - 1
    } else {
        0
    }
}

fn patch_has_lossy_style(patch: &crate::protocol::PaneSurfacePatch) -> bool {
    patch
        .rows
        .iter()
        .flat_map(|row| &row.cells)
        .any(|cell| !cell.ratatui_style_is_lossless())
}

fn row_fits_frame(row: &crate::protocol::PaneSurfacePatchRow, frame: &FrameData) -> bool {
    row.x
        .saturating_add(row.cells.len().min(u16::MAX as usize) as u16)
        <= frame.width
        && row.y < frame.height
}

fn apply_row(row: &mut crate::protocol::PaneSurfacePatchRow, frame: &mut FrameData) -> bool {
    if !row_fits_frame(row, frame) {
        return false;
    }
    let start = usize::from(row.y) * usize::from(frame.width) + usize::from(row.x);
    let end = start + row.cells.len();
    if end > frame.cells.len() {
        return false;
    }
    // Composition and the retained source each need a copy. Move the received
    // cells into the source instead of cloning them a second time.
    frame.cells[start..end].swap_with_slice(&mut row.cells);
    true
}

fn apply_patch_to_surface(
    surface: &mut crate::protocol::PaneSurfaceFrame,
    patch: &mut crate::protocol::PaneSurfacePatch,
) -> bool {
    for row in &mut patch.rows {
        if !apply_row(row, &mut surface.frame) {
            return false;
        }
    }
    for updated in &patch.panes {
        let Some(existing) = surface
            .panes
            .iter_mut()
            .find(|pane| pane.pane_id == updated.pane_id)
        else {
            return false;
        };
        *existing = updated.clone();
    }
    surface.frame.cursor = patch.cursor.clone();
    surface.surface_revision = patch.surface_revision;
    true
}

fn fast_path_blocker(
    state: &ClientShellState,
    current: &PaneSurfaceFrame,
    patch: &crate::protocol::PaneSurfacePatch,
) -> Option<&'static str> {
    if !state.simple_composition()
        || state.retained_composition.as_ref().is_none_or(|retained| {
            retained.mode != state.mode || retained.surface_revision != current.surface_revision
        })
        || state
            .snapshot
            .as_ref()
            .is_none_or(|snapshot| snapshot.revision != current.projection_revision)
    {
        Some("client_surface_patch.fallback.composition")
    } else if state.link_hover_blocks_patch(patch) {
        Some("client_surface_patch.fallback.link_hover")
    } else if state.selection_repaint_deadline.is_some() {
        Some("client_surface_patch.fallback.pending_selection")
    } else if patch.panes.iter().any(|pane| {
        let Some(previous) = current
            .panes
            .iter()
            .find(|previous| previous.pane_id == pane.pane_id)
        else {
            return true;
        };
        let selected = state
            .selection
            .as_ref()
            .is_some_and(|selection| selection.pane_id == pane.pane_id);
        let word = state
            .word_selection_gesture
            .as_ref()
            .is_some_and(|word| word.pane_id == pane.pane_id);
        let copy = state
            .copy_mode
            .as_ref()
            .filter(|copy| copy.pane_id == pane.pane_id);
        let text_changed = pane.content_revision != previous.content_revision;
        let coordinates_changed = pane.alternate_screen_active != previous.alternate_screen_active;
        !state
            .hits
            .panes
            .iter()
            .any(|hit| hit.pane_id == pane.pane_id)
            || ((selected || word) && (coordinates_changed || pane.scroll != previous.scroll))
            || (word && text_changed)
            || copy.is_some_and(|copy| {
                coordinates_changed
                    || pane.scroll != previous.scroll
                    || (pane.content_revision != copy.content_revision
                        && (!copy.search_matches.is_empty()
                            || copy.search_total != 0
                            || copy.search_current.is_some()
                            || copy.search_current_global.is_some()))
                    || pane.scroll.is_some_and(|scroll| {
                        usize::try_from(scroll.offset_from_bottom).unwrap_or(usize::MAX)
                            != copy.offset_from_bottom
                            || usize::try_from(scroll.max_offset_from_bottom).unwrap_or(usize::MAX)
                                != copy.max_offset_from_bottom
                    })
            })
    }) {
        Some("client_surface_patch.fallback.pane_state")
    } else {
        None
    }
}

fn pane_geometry_matches(
    left: &crate::protocol::PaneSurfacePane,
    right: &crate::protocol::PaneSurfacePane,
) -> bool {
    left.pane_id == right.pane_id
        && left.rect == right.rect
        && left.inner_rect == right.inner_rect
        && left.focused == right.focused
        && left.pixel_width == right.pixel_width
        && left.pixel_height == right.pixel_height
}

/// Spans covering every changed cell, or `None` when a change lies outside pane content.
fn changed_pane_rows(
    current: &crate::protocol::PaneSurfaceFrame,
    next: &crate::protocol::PaneSurfaceFrame,
) -> Option<Vec<crate::protocol::PaneSurfacePatchRow>> {
    let width = usize::from(next.frame.width);
    if width == 0 || current.frame.cells.len() != next.frame.cells.len() {
        return None;
    }
    let areas = || {
        next.panes
            .iter()
            .chain(&current.panes)
            .flat_map(|pane| std::iter::once(pane.inner_rect).chain(pane.scrollbar_rect))
    };
    let mut rows = Vec::new();
    for (y, (old, new)) in (0u16..).zip(
        current
            .frame
            .cells
            .chunks(width)
            .zip(next.frame.cells.chunks(width)),
    ) {
        let mut x = 0;
        while let Some(offset) = old[x..].iter().zip(&new[x..]).position(|(a, b)| a != b) {
            let start = x + offset;
            let end = areas().find_map(|area| {
                let end = usize::from(area.x) + usize::from(area.width);
                (y >= area.y
                    && y - area.y < area.height
                    && start >= usize::from(area.x)
                    && start < end)
                    .then_some(end.min(width))
            })?;
            let last = (start..end).rfind(|&x| old[x] != new[x])?;
            // Repaint the next cell too: a wide glyph may have covered it.
            let stop = (last + 2).min(end);
            rows.push(crate::protocol::PaneSurfacePatchRow {
                x: start as u16,
                y,
                cells: new[start..stop].to_vec(),
            });
            x = end;
        }
    }
    Some(rows)
}

impl ClientShellState {
    /// Applies a surface that only changes cells, the cursor, pane state, or images of the
    /// presented one, so visible images do not force every update to recompose the screen.
    /// The caller presents the images from [`Self::retained_graphics_output`]. Returns `None`,
    /// leaving `surface` intact, when it needs a complete composition.
    pub(crate) fn apply_pane_surface_update(
        &mut self,
        surface: &mut crate::protocol::PaneSurfaceFrame,
    ) -> Option<ClientComposedSurfacePatch> {
        let patch = self.surface_update_patch(surface)?;
        // Acknowledging an agent changes the sidebar.
        let current = self.pane_surface.as_ref()?;
        if surface.boot_id != current.boot_id
            || surface.surface_revision != current.surface_revision.saturating_add(1)
        {
            return None;
        }
        let (cols, rows) = self.last_composed_size?;
        let area = self.layout(cols, rows).pane_surface;
        let mut composed = self.compose_surface_patch(current, &patch, area)?;
        match (current.popup.as_deref(), surface.popup.as_deref()) {
            (None, None) => {}
            (Some(old), Some(next)) => self.append_popup_patch(&mut composed, old, next)?,
            _ => return None,
        }
        if self.acknowledge_active_surface_agents(surface) {
            return None;
        }
        self.graphics
            .set_scene(std::mem::take(&mut surface.graphics));
        let current = self.pane_surface.as_mut()?;
        std::mem::swap(current, surface);
        self.finish_surface_patch(area, &patch, patch_has_lossy_style(&patch));
        Some(composed)
    }

    fn surface_update_patch(
        &self,
        surface: &crate::protocol::PaneSurfaceFrame,
    ) -> Option<crate::protocol::PaneSurfacePatch> {
        let current = self.pane_surface.as_ref()?;
        if self.pending_pane_surface.is_some()
            || self.snapshot.as_ref()?.revision != surface.projection_revision
            || surface.projection_revision != current.projection_revision
            || surface.splits != current.splits
            || surface.frame.width != current.frame.width
            || surface.frame.height != current.frame.height
            || surface.frame.hyperlinks != current.frame.hyperlinks
            || !surface.frame.graphics.is_empty()
            || surface.panes.len() != current.panes.len()
            || !surface
                .panes
                .iter()
                .zip(&current.panes)
                .all(|(next, current)| pane_geometry_matches(current, next))
        {
            return None;
        }
        let mut patch = crate::protocol::PaneSurfacePatch {
            boot_id: surface.boot_id.clone(),
            projection_revision: surface.projection_revision,
            base_surface_revision: current.surface_revision,
            surface_revision: surface.surface_revision,
            rows: Vec::new(),
            panes: surface
                .panes
                .iter()
                .zip(&current.panes)
                .filter(|(next, current)| next != current)
                .map(|(next, _)| next.clone())
                .collect(),
            cursor: surface.frame.cursor.clone(),
        };
        if let Some(reason) = fast_path_blocker(self, current, &patch) {
            crate::render_prof::event(reason);
            return None;
        }
        patch.rows = changed_pane_rows(current, surface)?;
        Some(patch)
    }

    pub(crate) fn apply_pane_surface_patch(
        &mut self,
        mut patch: crate::protocol::PaneSurfacePatch,
    ) -> ClientPaneSurfacePatchOutcome {
        let Some(current) = self.pane_surface.as_ref() else {
            return ClientPaneSurfacePatchOutcome::Rejected;
        };
        if self.pane_surface_generation != self.active_snapshot_generation
            || patch.boot_id != current.boot_id
            || patch.projection_revision != current.projection_revision
            || patch.base_surface_revision != current.surface_revision
            || patch.surface_revision != current.surface_revision.saturating_add(1)
            || current.popup.is_some()
            || !current.graphics.placements.is_empty()
            || !current.graphics.retained_assets.is_empty()
        {
            return ClientPaneSurfacePatchOutcome::Rejected;
        }

        for updated in &patch.panes {
            let Some(existing) = current
                .panes
                .iter()
                .find(|pane| pane.pane_id == updated.pane_id)
            else {
                return ClientPaneSurfacePatchOutcome::Rejected;
            };
            if !pane_geometry_matches(existing, updated) {
                return ClientPaneSurfacePatchOutcome::Rejected;
            }
        }
        for row in &patch.rows {
            if !row_fits_frame(row, &current.frame)
                || row.cells.is_empty()
                || !patch.panes.iter().any(|pane| {
                    let terminal_row = row.x >= pane.inner_rect.x
                        && row.y >= pane.inner_rect.y
                        && row.y < pane.inner_rect.y.saturating_add(pane.inner_rect.height)
                        && row
                            .x
                            .saturating_add(row.cells.len().min(u16::MAX as usize) as u16)
                            <= pane.inner_rect.x.saturating_add(pane.inner_rect.width);
                    let scrollbar_rect = pane.scrollbar_rect.or_else(|| {
                        current
                            .panes
                            .iter()
                            .find(|existing| existing.pane_id == pane.pane_id)
                            .and_then(|existing| existing.scrollbar_rect)
                    });
                    let scrollbar_row = scrollbar_rect.is_some_and(|rect| {
                        row.x == rect.x
                            && row.y >= rect.y
                            && row.y < rect.y.saturating_add(rect.height)
                            && row.cells.len() == usize::from(rect.width)
                    });
                    terminal_row || scrollbar_row
                })
            {
                return ClientPaneSurfacePatchOutcome::Rejected;
            }
        }

        let blocker = fast_path_blocker(self, current, &patch);
        if let Some(reason) = blocker {
            crate::render_prof::event(reason);
        }
        let composed = self
            .last_composed_size
            .filter(|_| blocker.is_none())
            .and_then(|(cols, rows)| {
                let area = self.layout(cols, rows).pane_surface;
                self.compose_surface_patch(current, &patch, area)
                    .map(|composed| (area, composed))
            });
        let composed_patch = if let Some((area, composed)) = composed {
            let lossy = self
                .retained_composition
                .as_ref()
                .is_some_and(|retained| !retained.lossy)
                && patch_has_lossy_style(&patch);
            let applied = self
                .pane_surface
                .as_mut()
                .is_some_and(|surface| apply_patch_to_surface(surface, &mut patch));
            if !applied {
                return ClientPaneSurfacePatchOutcome::Rejected;
            }
            self.finish_surface_patch(area, &patch, lossy);
            Some(composed)
        } else {
            let mut next = current.clone();
            if !apply_patch_to_surface(&mut next, &mut patch) {
                return ClientPaneSurfacePatchOutcome::Rejected;
            }
            self.set_pane_surface(next);
            None
        };
        ClientPaneSurfacePatchOutcome::Applied(composed_patch)
    }

    fn compose_surface_patch(
        &self,
        current: &PaneSurfaceFrame,
        patch: &crate::protocol::PaneSurfacePatch,
        area: Rect,
    ) -> Option<ClientComposedSurfacePatch> {
        let retained = self.retained_composition.as_ref()?;
        let bar = retained.bar();
        let popup = self.hits.popup.as_ref();
        let normalize = retained.decorations.normalize || popup.is_some();
        if normalize && retained.linked {
            return None;
        }
        let styles = normalize.then(|| DecorationStyles::new(self));
        let (cols, _) = self.last_composed_size?;
        let mut rows = Vec::new();
        for row in &patch.rows {
            let y = area.y.saturating_add(row.y);
            if y >= area.bottom() {
                continue;
            }
            let old_start =
                usize::from(row.y) * usize::from(current.frame.width) + usize::from(row.x);
            let old = current
                .frame
                .cells
                .get(old_start..old_start + row.cells.len())?;
            let start = area.x.saturating_add(row.x);
            let span = Rect::new(start, y, row.cells.len() as u16, 1);
            let popup = popup.filter(|hit| hit.rect.intersects(span));
            let bar = bar.filter(|bar| bar.intersects(span));
            let decorations = retained.decorations.for_patch_row(span);
            let mut tail = 0usize;
            for (i, (old, cell)) in old.iter().zip(&row.cells).enumerate() {
                let x = start.saturating_add(i as u16);
                if x >= area.right()
                    || popup.is_some_and(|hit| contains(hit.rect, (x, y)))
                    || bar.is_some_and(|bar| contains(bar, (x, y)))
                {
                    if tail > 0 && x < cols {
                        return None;
                    }
                    tail = 0;
                    continue;
                }
                if old == cell && tail == 0 {
                    continue;
                }
                let mut after = if decorations.as_ref().is_some_and(|spans| spans.contains(x))
                    || (normalize
                        && ((retained.lossy && !old.ratatui_style_is_lossless())
                            || !cell.ratatui_style_is_lossless()))
                {
                    let paint = |cell| retained.decorations.paint_cell(cell, x, y, styles.as_ref());
                    let after = paint(cell);
                    if tail == 0 && paint(old) == after {
                        continue;
                    }
                    after
                } else {
                    cell.clone()
                };
                // The full renderer repaints cells a former wide glyph no longer covers,
                // even when those cells are otherwise identical. Painting keeps symbols.
                tail = tail.saturating_sub(1).max(uncovered_tail(old, cell));
                after.hyperlink = after
                    .hyperlink
                    .filter(|&index| (index as usize) < current.frame.hyperlinks.len());
                push_cell(&mut rows, x, y, after);
            }
            if tail > 0
                && usize::from(area.x) + usize::from(row.x) + row.cells.len() < usize::from(cols)
            {
                return None;
            }
        }
        let cursor = if popup.is_some() {
            self.retained_cursor(current, area, bar)
        } else if self.mode == ClientShellMode::Copy {
            None
        } else {
            patch
                .cursor
                .as_ref()
                .filter(|cursor| {
                    cursor.x < current.frame.width.min(area.width)
                        && cursor.y < current.frame.height.min(area.height)
                })
                .map(|cursor| crate::protocol::CursorState {
                    x: area.x + cursor.x,
                    y: area.y + cursor.y,
                    visible: cursor.visible,
                    shape: cursor.shape,
                })
                .filter(|cursor| bar.is_none_or(|bar| bar.y != cursor.y))
        };
        Some(ClientComposedSurfacePatch { rows, cursor })
    }

    fn append_popup_patch(
        &self,
        patch: &mut ClientComposedSurfacePatch,
        old: &ClientShellPopupSurface,
        next: &ClientShellPopupSurface,
    ) -> Option<()> {
        if old.terminal_id != next.terminal_id
            || old.title != next.title
            || old.width != next.width
            || old.height != next.height
            || old.frame.width != next.frame.width
            || old.frame.height != next.frame.height
            || old.frame.hyperlinks != next.frame.hyperlinks
            || !next.frame.graphics.is_empty()
            || old.frame.cells.len() != next.frame.cells.len()
        {
            return None;
        }
        let Some(hit) = self.hits.popup.as_ref() else {
            return Some(());
        };
        if hit.pane_id != next.terminal_id {
            return None;
        }
        let bar = self.retained_composition.as_ref()?.bar();
        let width = usize::from(next.frame.width);
        if width > 0 {
            for (y, (before, after)) in old
                .frame
                .cells
                .chunks(width)
                .zip(next.frame.cells.chunks(width))
                .take(usize::from(hit.inner_rect.height))
                .enumerate()
            {
                let y = hit.inner_rect.y + y as u16;
                let mut tail = 0usize;
                for (x, (before, after)) in before
                    .iter()
                    .zip(after)
                    .take(usize::from(hit.inner_rect.width))
                    .enumerate()
                {
                    let x = hit.inner_rect.x + x as u16;
                    if bar.is_some_and(|bar| contains(bar, (x, y))) {
                        if tail > 0 {
                            return None;
                        }
                        continue;
                    }
                    if before != after || tail > 0 {
                        tail = tail.saturating_sub(1).max(uncovered_tail(before, after));
                        let mut cell = after.clone();
                        // The main surface is unlinked on this path, so popup IDs need no offset.
                        cell.hyperlink = cell
                            .hyperlink
                            .filter(|&index| (index as usize) < old.frame.hyperlinks.len());
                        push_cell(&mut patch.rows, x, y, cell);
                    }
                }
                if tail > 0 {
                    return None;
                }
            }
        }
        patch.cursor = super::decoration::projected_cursor(&next.frame, hit.inner_rect)
            .filter(|cursor| bar.is_none_or(|bar| bar.y != cursor.y));
        Some(())
    }

    fn finish_surface_patch(
        &mut self,
        area: Rect,
        patch: &crate::protocol::PaneSurfacePatch,
        lossy: bool,
    ) {
        if let Some(retained) = self.retained_composition.as_mut() {
            retained.surface_revision = patch.surface_revision;
            retained.lossy |= lossy;
        }
        if let Some(popup) = self
            .pane_surface
            .as_ref()
            .and_then(|surface| surface.popup.as_deref())
        {
            if let Some(hit) = self.hits.popup.as_mut() {
                hit.mouse_reporting = popup.mouse_reporting;
                hit.sgr_pixel_mouse = popup.sgr_pixel_mouse;
                hit.pixel_width = popup.pixel_width;
                hit.pixel_height = popup.pixel_height;
            }
            self.popup_pending = false;
            self.popup_pending_deadline = None;
        }
        for updated in &patch.panes {
            if let Some(copy) = self.copy_mode.as_mut().filter(|copy| {
                copy.pane_id == updated.pane_id && copy.content_revision != updated.content_revision
            }) {
                // The fast path only admits revisions that cannot remove rendered matches.
                copy.content_revision = updated.content_revision;
                copy.search_generation = copy.search_generation.saturating_add(1);
                copy.copy_after_search = false;
            }
            if let Some(hit) = self
                .hits
                .panes
                .iter_mut()
                .find(|hit| hit.pane_id == updated.pane_id)
            {
                update_pane_hit(hit, updated, area);
            }
            if let (Some(target), Some(scroll)) = (
                self.pane_scroll_targets.get(&updated.pane_id).copied(),
                updated.scroll,
            ) {
                let target = target
                    .min(usize::try_from(scroll.max_offset_from_bottom).unwrap_or(usize::MAX));
                if usize::try_from(scroll.offset_from_bottom).unwrap_or(usize::MAX) == target {
                    self.pane_scroll_targets.remove(&updated.pane_id);
                }
            }
        }
        self.invalidate_link_hover();
        self.reconcile_input_source();
    }
}

fn update_pane_hit(hit: &mut PaneHit, pane: &PaneSurfacePane, area: Rect) {
    hit.scrollbar_rect = pane.scrollbar_rect.map(|rect| {
        Rect::new(
            area.x.saturating_add(rect.x),
            area.y.saturating_add(rect.y),
            rect.width,
            rect.height,
        )
    });
    hit.scroll = pane.scroll.map(|metrics| crate::pane::ScrollMetrics {
        offset_from_bottom: usize::try_from(metrics.offset_from_bottom).unwrap_or(usize::MAX),
        max_offset_from_bottom: usize::try_from(metrics.max_offset_from_bottom)
            .unwrap_or(usize::MAX),
        viewport_rows: usize::try_from(metrics.viewport_rows).unwrap_or(usize::MAX),
    });
    hit.mouse_reporting = pane.mouse_reporting;
    hit.sgr_pixel_mouse = pane.sgr_pixel_mouse;
    hit.pixel_width = pane.pixel_width;
    hit.pixel_height = pane.pixel_height;
}

#[cfg(test)]
pub(crate) fn apply_composed_surface_patch(
    frame: &FrameData,
    patch: ClientComposedSurfacePatch,
) -> Option<FrameData> {
    let mut next = frame.clone();
    for mut row in patch.rows {
        if !apply_row(&mut row, &mut next) {
            return None;
        }
    }
    next.cursor = patch.cursor;
    Some(next)
}
