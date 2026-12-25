use super::decoration::{
    push_cell, DecorationStyles, Decorations, RetainedComposition, RetainedModeBar,
};
use super::*;
use crate::protocol::CellData;

fn start_buffered<'a>(
    buffer: &'a mut Buffer,
    frame: &FrameData,
    buffered: &mut bool,
) -> &'a mut Buffer {
    if !std::mem::replace(buffered, true) {
        for (source, target) in frame.cells.iter().zip(&mut buffer.content) {
            source.copy_to_ratatui_cell(target);
        }
    }
    buffer
}

fn checkpoint_links(frame: &mut FrameData, buffer: &Buffer) {
    // Once a widget changes a linked symbol, a later widget must not revive that link.
    if !frame.hyperlinks.is_empty() {
        frame.replace_from_ratatui_buffer_preserving_effects(buffer, frame.cursor.clone());
    }
}

fn restore_buffer_bar(buffer: &mut Buffer, bar: Option<Rect>, cells: Option<&[CellData]>) {
    if let (Some(bar), Some(cells)) = (bar, cells) {
        for (x, source) in (bar.x..bar.right()).zip(cells) {
            source.copy_to_ratatui_cell(&mut buffer[(x, bar.y)]);
        }
    }
}

fn apply_popup_to_buffer(
    frame: &mut FrameData,
    buffer: &mut Buffer,
    popup: &mut Option<(&FrameData, Rect)>,
) {
    if let Some((source, area)) = popup.take() {
        checkpoint_links(frame, buffer);
        blit_pane_surface(frame, source, area);
        for y in 0..area.height.min(source.height) {
            let row = usize::from(y) * usize::from(source.width);
            for x in 0..area.width.min(source.width) {
                if let Some(cell) = source.cells.get(row + usize::from(x)) {
                    cell.copy_to_ratatui_cell(&mut buffer[(area.x + x, area.y + y)]);
                }
            }
        }
    }
}

fn restore_mode_bar(
    frame: &mut FrameData,
    bar: Option<Rect>,
    cells: Option<&[crate::protocol::CellData]>,
) {
    let (Some(bar), Some(cells)) = (bar, cells) else {
        return;
    };
    let start = usize::from(bar.y) * usize::from(frame.width) + usize::from(bar.x);
    frame.cells[start..start + usize::from(bar.width)].clone_from_slice(cells);
    if frame
        .cursor
        .as_ref()
        .is_some_and(|cursor| cursor.y == bar.y)
    {
        frame.cursor = None;
    }
}

fn buffer_row_start(buffer: &Buffer, x: u16, y: u16) -> usize {
    usize::from(y - buffer.area.y) * usize::from(buffer.area.width) + usize::from(x - buffer.area.x)
}

fn copy_buffer_region(buffer: &Buffer, area: Rect) -> Buffer {
    let width = usize::from(area.width);
    let mut content = Vec::with_capacity(width * usize::from(area.height));
    for y in area.y..area.bottom() {
        let start = buffer_row_start(buffer, area.x, y);
        content.extend_from_slice(&buffer.content[start..start + width]);
    }
    Buffer { area, content }
}

fn bound_overlay_hyperlinks(frame: &mut FrameData) {
    // Keep the table stable for the lifetime of the overlay base, including links
    // currently hidden by the modal. Only a new base can introduce other links.
    // A clipped pane can supply more entries than there are screen cells.
    if frame.hyperlinks.len() <= frame.cells.len() {
        return;
    }
    let mut old = std::mem::take(&mut frame.hyperlinks);
    let mut remapped = std::collections::HashMap::new();
    for cell in &mut frame.cells {
        if let Some(id) = cell.hyperlink {
            cell.hyperlink = Some(*remapped.entry(id).or_insert_with(|| {
                let next = frame.hyperlinks.len() as u32;
                frame.hyperlinks.push(std::mem::take(&mut old[id as usize]));
                next
            }));
        }
    }
}

fn copy_overlay_hyperlinks(frame: &FrameData, base: &Buffer) -> Vec<Option<u32>> {
    let mut links = Vec::new();
    if frame.hyperlinks.is_empty() {
        return links;
    }
    let width = usize::from(base.area.width);
    for (row, (y, cells)) in (base.area.y..base.area.bottom())
        .zip(base.content.chunks_exact(width))
        .enumerate()
    {
        let start = usize::from(y) * usize::from(frame.width) + usize::from(base.area.x);
        for (col, (cell, source)) in cells
            .iter()
            .zip(&frame.cells[start..start + width])
            .enumerate()
        {
            if let Some(id) = source
                .hyperlink
                .filter(|_| source.symbol.as_str() == cell.symbol())
            {
                if links.is_empty() {
                    links.resize(base.content.len(), None);
                }
                links[row * width + col] = Some(id);
            }
        }
    }
    links
}

struct OverlayBase {
    kind: ClientShellOverlayKind,
    mode: ClientShellMode,
    snapshot_revision: u64,
    surface_revision: u64,
    generation: Option<u64>,
    palette: Palette,
    active_endpoint: ClientEndpointId,
    endpoints: Vec<(ClientEndpointId, ClientEndpointStatus, Option<u64>, String)>,
}

impl OverlayBase {
    fn matches(&self, state: &ClientShellState) -> bool {
        Some(self.kind) == state.overlay_patch_kind()
            && self.mode == state.mode
            && state
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.revision == self.snapshot_revision)
            && state.pane_surface.as_ref().is_some_and(|surface| {
                surface.surface_revision == self.surface_revision
                    && surface.projection_revision == self.snapshot_revision
            })
            && self.generation == state.active_snapshot_generation
            && self.active_endpoint == state.active_endpoint_id
            && self.palette == state.config.palette
            && self.endpoints.len() == state.endpoints.len()
            && self.endpoints.iter().zip(&state.endpoints).all(
                |((id, status, epoch, label), endpoint)| {
                    *id == endpoint.endpoint_id
                        && *status == endpoint.status
                        && *epoch == endpoint.navigator_snapshot_epoch()
                        && *label == endpoint.label
                },
            )
    }
}

pub(super) struct RetainedOverlay {
    stamp: OverlayBase,
    base: Buffer,
    // Indices into the presented frame's table, empty for an unlinked base region.
    base_hyperlinks: Vec<Option<u32>>,
    scratch: Buffer,
    cover: Rect,
    #[cfg(test)]
    pub(super) cells_visited: usize,
}

impl RetainedOverlay {
    fn diff(&mut self, displayed: &Buffer) -> Option<Vec<crate::protocol::PaneSurfacePatchRow>> {
        use crate::protocol::render_ansi::cell_width;

        let mut patch = Vec::new();
        let area = self.base.area;
        let width = usize::from(area.width);
        #[cfg(test)]
        {
            self.cells_visited = 0;
        }
        for (row, (y, after)) in (area.y..area.bottom())
            .zip(self.scratch.content.chunks_exact(width))
            .enumerate()
        {
            let start = buffer_row_start(displayed, area.x, y);
            let before = &displayed.content[start..start + width];
            let mut repaint_tail = 0usize;
            for (col, (old, new)) in before.iter().zip(after).enumerate() {
                #[cfg(test)]
                {
                    self.cells_visited += 1;
                }
                if old == new && repaint_tail == 0 {
                    continue;
                }
                let mut cell = CellData::from_ratatui_cell(new);
                let index = row * width + col;
                // As in a full composition, styling alone does not remove a link.
                cell.hyperlink = self
                    .base_hyperlinks
                    .get(index)
                    .copied()
                    .flatten()
                    .filter(|_| self.base.content[index].symbol() == new.symbol());
                repaint_tail = repaint_tail.saturating_sub(1);
                if old.symbol() != new.symbol()
                    && (!old.symbol().is_ascii() || old.symbol().len() > 1)
                {
                    let old_width = cell_width(&CellData::from_ratatui_cell(old));
                    if old_width > cell_width(&cell) {
                        // The encoder needs the cells uncovered by a narrower glyph even
                        // when those cells themselves are unchanged in the frame.
                        repaint_tail = repaint_tail.max(old_width - 1);
                    }
                }
                push_cell(&mut patch, area.x + col as u16, y, cell);
            }
            if repaint_tail != 0 && area.right() != displayed.area.right() {
                return None;
            }
        }
        Some(patch)
    }
}

struct SidebarRows {
    workspace_scroll: usize,
    agent_scroll: usize,
    section_split: f32,
    buffers: Vec<Buffer>,
}

pub(super) struct MetadataPatch {
    layout: ClientShellLayout,
    revision: u64,
    surface_revision: u64,
    tab_bar_dirty: bool,
    tab_switched: bool,
    sidebar_rows: Option<SidebarRows>,
    pub(super) hits: Option<ShellHitMap>,
}

impl MetadataPatch {
    pub(super) fn invalidate_sidebar_rows(&mut self) {
        self.sidebar_rows = None;
    }
}

fn same_snapshot_topology(
    old: &ClientShellSnapshot,
    new: &ClientShellSnapshot,
    tab_switched: bool,
) -> bool {
    old.boot_id == new.boot_id
        && old.focused_workspace_id == new.focused_workspace_id
        && (tab_switched
            || (old.focused_tab_id == new.focused_tab_id
                && old.focused_pane_id == new.focused_pane_id))
        && old.workspaces.len() == new.workspaces.len()
        && old.workspaces.iter().zip(&new.workspaces).all(|(a, b)| {
            a.workspace_id == b.workspace_id
                && (a.active_tab_id == b.active_tab_id
                    || (tab_switched
                        && Some(a.workspace_id.as_str()) == old.focused_workspace_id.as_deref()))
                && a.focused == b.focused
        })
        && old.tabs.len() == new.tabs.len()
        && old.tabs.iter().zip(&new.tabs).all(|(a, b)| {
            a.tab_id == b.tab_id
                && a.workspace_id == b.workspace_id
                && a.zoomed == b.zoomed
                && (tab_switched || a.focused == b.focused)
        })
        && old.panes.len() == new.panes.len()
        && old.panes.iter().zip(&new.panes).all(|(a, b)| {
            a.pane_id == b.pane_id
                && a.tab_id == b.tab_id
                && a.workspace_id == b.workspace_id
                && (tab_switched || a.focused == b.focused)
        })
        && old.config_diagnostic == new.config_diagnostic
        && old.product_announcement == new.product_announcement
        && old.release_notes == new.release_notes
        && old.update_available == new.update_available
        && old.commands == new.commands
        && old.server_keybindings_toml == new.server_keybindings_toml
}

fn install_pane_hits(
    hits: &mut ShellHitMap,
    surface: &PaneSurfaceFrame,
    area: Rect,
    mouse_capture: bool,
) {
    let translate = |rect: crate::protocol::SurfaceRect| {
        Rect::new(
            area.x.saturating_add(rect.x),
            area.y.saturating_add(rect.y),
            rect.width,
            rect.height,
        )
    };
    hits.panes = surface
        .panes
        .iter()
        .map(|pane| PaneHit {
            rect: translate(pane.rect),
            inner_rect: translate(pane.inner_rect),
            scrollbar_rect: pane.scrollbar_rect.map(translate),
            scroll: pane.scroll.map(|metrics| crate::pane::ScrollMetrics {
                offset_from_bottom: usize::try_from(metrics.offset_from_bottom)
                    .unwrap_or(usize::MAX),
                max_offset_from_bottom: usize::try_from(metrics.max_offset_from_bottom)
                    .unwrap_or(usize::MAX),
                viewport_rows: usize::try_from(metrics.viewport_rows).unwrap_or(usize::MAX),
            }),
            pane_id: pane.pane_id.clone(),
            popup: false,
            mouse_reporting: pane.mouse_reporting,
            sgr_pixel_mouse: pane.sgr_pixel_mouse,
            pixel_width: pane.pixel_width,
            pixel_height: pane.pixel_height,
        })
        .collect();
    if mouse_capture {
        let topology_signature = pane_surface_topology_signature(surface);
        hits.pane_splits = surface
            .splits
            .iter()
            .map(|split| PaneSplitHit {
                direction: split.direction,
                pos: match split.direction {
                    crate::protocol::PaneSurfaceSplitDirection::Horizontal => {
                        area.x.saturating_add(split.pos)
                    }
                    crate::protocol::PaneSurfaceSplitDirection::Vertical => {
                        area.y.saturating_add(split.pos)
                    }
                },
                area: translate(split.area),
                hit_rect: translate(split.hit_rect),
                path: split.path.clone(),
                topology_signature,
            })
            .collect();
    } else {
        hits.pane_splits.clear();
    }
}

fn chrome_buffer_diff(
    displayed: &Buffer,
    next: &Buffer,
    patch: &mut Vec<crate::protocol::PaneSurfacePatchRow>,
) -> Option<()> {
    for y in next.area.y..next.area.bottom() {
        let start = buffer_row_start(displayed, next.area.x, y);
        let src = buffer_row_start(next, next.area.x, y);
        let width = usize::from(next.area.width);
        let mut tail = 0usize;
        for (i, (before, after)) in displayed.content[start..start + width]
            .iter()
            .zip(&next.content[src..src + width])
            .enumerate()
        {
            if before != after || tail != 0 {
                let cell = CellData::from_ratatui_cell(after);
                tail = tail.saturating_sub(1);
                if before.symbol() != after.symbol() {
                    tail = tail.max(surface_patch::uncovered_tail(
                        &CellData::from_ratatui_cell(before),
                        &cell,
                    ));
                }
                push_cell(patch, next.area.x + i as u16, y, cell);
            }
        }
        if tail != 0 && next.area.right() != displayed.area.right() {
            return None;
        }
    }
    Some(())
}

fn copy_chrome_buffer(displayed: &mut Buffer, next: &Buffer) {
    for y in next.area.y..next.area.bottom() {
        let start = buffer_row_start(displayed, next.area.x, y);
        let src = buffer_row_start(next, next.area.x, y);
        let width = usize::from(next.area.width);
        displayed.content[start..start + width].clone_from_slice(&next.content[src..src + width]);
    }
}

impl ClientShellState {
    fn metadata_patch_eligible(&self) -> bool {
        self.simple_composition()
            && self.mode == ClientShellMode::Terminal
            && self.selection.is_none()
            && self.word_selection_gesture.is_none()
            && self.copy_mode.is_none()
            && self.link_hover.is_none()
            && self.workspace_press.is_none()
            && self.tab_press.is_none()
            && self.pending_workspace_highlight.is_none()
            && self.popup_terminal_id.is_none()
            && !self.popup_pending
            && self.selection_repaint_deadline.is_none()
            && self
                .retained_composition
                .as_ref()
                .is_some_and(|composition| {
                    composition.mode == self.mode
                        && !composition.linked
                        && composition.bar().is_none()
                })
    }

    fn metadata_sidebar_rows(
        &self,
        old: &ClientShellSnapshot,
        new: &ClientShellSnapshot,
        sidebar: Rect,
    ) -> Option<Vec<Buffer>> {
        if sidebar.is_empty() {
            return Some(Vec::new());
        }
        if self.sidebar_collapsed
            || !self.config.mouse_capture
            || self.endpoints.len() > 1
            || self.reveal_focused_workspace
            || self.reveal_navigation_workspace
            || self.config.agent_panel_sort != crate::config::AgentPanelSortConfig::Spaces
            || old.agent_view_label.is_some()
            || new.agent_view_label.is_some()
            || old.agents.len() != new.agents.len()
            || super::global_menu::global_menu_attention(old)
                != super::global_menu::global_menu_attention(new)
            || old
                .panes
                .iter()
                .zip(&new.panes)
                .any(|(a, b)| a.label != b.label)
            || old
                .tabs
                .iter()
                .zip(&new.tabs)
                .any(|(a, b)| a.label != b.label || a.custom_label != b.custom_label)
        {
            return None;
        }

        let palette = &self.config.palette;
        let sidebar_renderer = &self.config.spaces;
        let mut rows = Vec::new();
        for (index, (a, b)) in old.workspaces.iter().zip(&new.workspaces).enumerate() {
            if a.worktree.is_some() || b.worktree.is_some() || a.label != b.label {
                return None;
            }
            if a == b {
                continue;
            }
            let new_rows =
                render::sidebar::workspace_rows(b, b.agent_status, false, sidebar_renderer);
            let old_rows =
                render::sidebar::workspace_rows(a, a.agent_status, false, sidebar_renderer);
            if new_rows.len().max(1) != old_rows.len().max(1) {
                return None;
            }
            if let Some(hit) = self
                .hits
                .workspaces
                .iter()
                .find(|hit| hit.workspace_id == b.workspace_id)
            {
                let mut row = Buffer::empty(hit.rect);
                let bg = if b.focused {
                    palette.active_row_bg
                } else {
                    palette.sidebar_bg
                };
                row.set_style(hit.rect, Style::default().bg(bg));
                render::sidebar::render_workspace_rows(
                    &mut row,
                    hit.rect,
                    b.agent_status,
                    self.config.status_indicators,
                    &WorkspaceEntry {
                        index,
                        indented: false,
                        last_child: false,
                    },
                    new_rows,
                    b.focused,
                    false,
                    false,
                    false,
                    palette,
                );
                rows.push(row);
            }
        }
        for (a, b) in old.agents.iter().zip(&new.agents) {
            if a.pane_id != b.pane_id || a.tab_id != b.tab_id || a.workspace_id != b.workspace_id {
                return None;
            }
            if a == b {
                continue;
            }
            let next = super::agent_sidebar::single_agent_row(new, &self.config, b)?;
            let prev = super::agent_sidebar::single_agent_row(old, &self.config, a)?;
            if next.rows.len().max(1) != prev.rows.len().max(1) {
                return None;
            }
            if let Some((rect, _)) = self.hits.agents.iter().find(|(_, id)| *id == b.pane_id) {
                if rect.intersects(self.hits.sidebar_toggle) {
                    return None;
                }
                let mut row = Buffer::empty(*rect);
                row.set_style(*rect, Style::default().bg(palette.sidebar_bg));
                super::agent_sidebar::render_agent_row(&mut row, *rect, &next, &self.config);
                rows.push(row);
            }
        }
        Some(rows)
    }

    pub(super) fn plan_metadata_patch(&self, next: &ClientShellSnapshot) -> Option<MetadataPatch> {
        if !self.metadata_patch_eligible() || self.pending_metadata_patch.is_some() {
            return None;
        }
        let current = self.snapshot.as_deref()?;
        let surface = self.pane_surface.as_ref()?;
        let baseline = self.retained_composition.as_ref()?;
        let tab_switched = current.focused_tab_id.is_some()
            && next.focused_tab_id.is_some()
            && current.focused_tab_id != next.focused_tab_id
            && current.focused_workspace_id.is_some()
            && self.pane_scroll_in_flight.is_empty()
            && self.pane_scroll_queued.is_empty()
            && self.pane_scroll_targets.is_empty()
            && surface.frame.graphics.is_empty()
            && !baseline.lossy
            && !baseline.decorations.normalize;
        if current.revision != surface.projection_revision
            || baseline.surface_revision != surface.surface_revision
            || !same_snapshot_topology(current, next, tab_switched)
        {
            return None;
        }
        let (cols, rows) = self.last_composed_size?;
        let layout = self.layout(cols, rows);
        if !layout.mobile_header.is_empty() {
            return None;
        }
        let tab_bar_dirty = tab_switched
            || current.tab_bar_right != next.tab_bar_right
            || current.tab_bar_right_separator != next.tab_bar_right_separator
            || next.tabs.iter().zip(&current.tabs).any(|(a, b)| {
                Some(a.workspace_id.as_str()) == current.focused_workspace_id.as_deref()
                    && (a.label != b.label || a.custom_label != b.custom_label)
            });
        Some(MetadataPatch {
            layout,
            revision: next.revision,
            surface_revision: surface.surface_revision,
            tab_bar_dirty,
            tab_switched,
            sidebar_rows: (!tab_switched)
                .then(|| self.metadata_sidebar_rows(current, next, layout.sidebar))
                .flatten()
                .map(|buffers| SidebarRows {
                    workspace_scroll: self.workspace_scroll,
                    agent_scroll: self.agent_scroll,
                    section_split: self.sidebar_section_split,
                    buffers,
                }),
            hits: None,
        })
    }

    pub(crate) fn install_retained_metadata_surface(
        &mut self,
        surface: &mut Option<PaneSurfaceFrame>,
        grid: &crate::protocol::surface_reuse::RetainedGrid,
        cols: u16,
        rows: u16,
    ) -> Option<Option<surface_patch::ClientComposedSurfacePatch>> {
        let next = surface.as_ref()?;
        let pending = self.pending_metadata_patch.as_ref()?;
        let old = self.pane_surface.as_ref()?;
        if pending.tab_switched
            || next.boot_id != old.boot_id
            || grid.base_projection_revision != old.projection_revision
            || grid.base_surface_revision != old.surface_revision
            || next.projection_revision != pending.revision
            || pending.surface_revision != old.surface_revision
            || next.surface_revision != old.surface_revision.saturating_add(1)
            || next.frame.width != old.frame.width
            || next.frame.height != old.frame.height
            || next.frame.hyperlinks != old.frame.hyperlinks
            || !next.frame.graphics.is_empty()
            || next.panes != old.panes
            || next.splits != old.splits
            || old.popup.is_some()
            || self.last_composed_size != Some((cols, rows))
            || !self.metadata_patch_eligible()
        {
            return None;
        }
        let old = self.pane_surface.as_mut()?;
        let mut next = surface.take()?;
        next.frame.cells = std::mem::take(&mut old.frame.cells);
        self.set_pane_surface(next);
        Some(self.paint_metadata_patch(cols, rows, Vec::new()))
    }

    /// Installs the exact successor for the retained metadata baseline. A full
    /// server surface (including older endpoints) is checked cell by cell, but
    /// only changed cells are converted/copied. Terminal chrome and the sidebar
    /// share the same patch and coherent projection revision.
    pub(crate) fn install_surface_with_chrome_patch(
        &mut self,
        next: PaneSurfaceFrame,
        cols: u16,
        rows: u16,
    ) -> Option<surface_patch::ClientComposedSurfacePatch> {
        let can_patch = self.pending_metadata_patch.as_ref().is_some_and(|pending| {
            self.pane_surface.as_ref().is_some_and(|old| {
                old.boot_id == next.boot_id
                    && old.surface_revision == pending.surface_revision
                    && next.projection_revision == pending.revision
                    && next.surface_revision == old.surface_revision.saturating_add(1)
                    && (pending.tab_switched
                        || (old.panes == next.panes && old.splits == next.splits))
                    && old.popup.is_none()
                    && next.popup.is_none()
                    && next.frame.hyperlinks.is_empty()
                    && next.frame.graphics.is_empty()
                    && self.last_composed_size == Some((cols, rows))
                    && self.metadata_patch_eligible()
            })
        });
        let cells = can_patch
            .then(|| self.metadata_surface_rows(&next))
            .flatten();
        self.set_pane_surface(next);
        match cells {
            Some(cells) => self.paint_metadata_patch(cols, rows, cells),
            None => {
                self.pending_metadata_patch = None;
                None
            }
        }
    }

    fn metadata_surface_rows(
        &self,
        next: &PaneSurfaceFrame,
    ) -> Option<Vec<crate::protocol::PaneSurfacePatchRow>> {
        let old = &self.pane_surface.as_ref()?.frame;
        let area = self.pending_metadata_patch.as_ref()?.layout.pane_surface;
        let new = &next.frame;
        let width = usize::from(new.width);
        if width == 0
            || old.width != new.width
            || old.height != new.height
            || area.width != new.width
            || area.height != new.height
            || old.cells.len() != width * usize::from(new.height)
            || old.cells.len() != new.cells.len()
        {
            return None;
        }
        let mut patch = Vec::new();
        for (y, (before, after)) in (area.y..area.bottom()).zip(
            old.cells
                .chunks_exact(width)
                .zip(new.cells.chunks_exact(width)),
        ) {
            let mut tail = 0usize;
            for (x, (before, after)) in (area.x..area.right()).zip(before.iter().zip(after)) {
                if before != after || tail != 0 {
                    tail = tail
                        .saturating_sub(1)
                        .max(surface_patch::uncovered_tail(before, after));
                    let mut cell = after.clone();
                    cell.hyperlink = None;
                    push_cell(&mut patch, x, y, cell);
                }
            }
        }
        Some(patch)
    }

    pub(crate) fn plan_inactive_metadata_patch(&mut self) {
        if self.pending_metadata_patch.is_none() {
            self.pending_metadata_patch = self
                .snapshot
                .as_deref()
                .and_then(|current| self.plan_metadata_patch(current));
        }
    }

    pub(crate) fn metadata_chrome_patch(
        &mut self,
        cols: u16,
        rows: u16,
    ) -> Option<surface_patch::ClientComposedSurfacePatch> {
        let pending = self.pending_metadata_patch.as_ref()?;
        let surface = self.pane_surface.as_ref()?;
        if surface.projection_revision != pending.revision
            || surface.surface_revision != pending.surface_revision
        {
            return None;
        }
        self.paint_metadata_patch(cols, rows, Vec::new())
    }

    fn paint_metadata_patch(
        &mut self,
        cols: u16,
        rows: u16,
        mut patch_rows: Vec<crate::protocol::PaneSurfacePatchRow>,
    ) -> Option<surface_patch::ClientComposedSurfacePatch> {
        let pending = self.pending_metadata_patch.take()?;
        if !self.metadata_patch_eligible()
            || self.last_composed_size != Some((cols, rows))
            || self.layout(cols, rows) != pending.layout
        {
            return None;
        }
        let snapshot = self.snapshot.as_deref()?;
        let surface = self.pane_surface.as_ref()?;
        if snapshot.revision != surface.projection_revision || snapshot.revision != pending.revision
        {
            return None;
        }
        let mut old_hits = pending
            .hits
            .unwrap_or_else(|| std::mem::take(&mut self.hits));
        let displayed = self.composition_buffer.as_mut()?;
        let reuse_sidebar = pending.sidebar_rows.filter(|rows| {
            rows.workspace_scroll == self.workspace_scroll
                && rows.agent_scroll == self.agent_scroll
                && rows.section_split == self.sidebar_section_split
                && !self.reveal_focused_workspace
                && !self.reveal_navigation_workspace
        });
        let mut hits = if let Some(sidebar_rows) = reuse_sidebar {
            for row in sidebar_rows.buffers {
                chrome_buffer_diff(displayed, &row, &mut patch_rows)?;
                copy_chrome_buffer(displayed, &row);
            }
            std::mem::take(&mut old_hits)
        } else {
            let mut sidebar = Buffer::empty(pending.layout.sidebar);
            let hits = render::render_shell(
                &mut sidebar,
                ClientShellLayout {
                    sidebar: pending.layout.sidebar,
                    tab_bar: Rect::default(),
                    mobile_header: Rect::default(),
                    pane_surface: Rect::default(),
                },
                snapshot,
                &self.config,
                render::ShellRenderState {
                    machine_diagnostics: &self.machine_diagnostics,
                    endpoints: &self.endpoints,
                    active_endpoint_id: &self.active_endpoint_id,
                    collapsed_endpoints: &self.collapsed_endpoints,
                    collapsed_groups: &self.collapsed_groups,
                    remote_collapsed_groups: &self.remote_collapsed_groups,
                    workspace_scroll: &mut self.workspace_scroll,
                    agent_scroll: &mut self.agent_scroll,
                    tab_scroll: &mut self.tab_scroll,
                    reveal_focused_workspace: &mut self.reveal_focused_workspace,
                    reveal_focused_tab: &mut self.reveal_focused_tab,
                    sidebar_collapsed: self.sidebar_collapsed,
                    sidebar_section_split: self.sidebar_section_split,
                    tab_drag_insert_index: None,
                    selected_workspace_id: None,
                    reveal_navigation_workspace: &mut self.reveal_navigation_workspace,
                    dragged_workspace_id: None,
                    workspace_drop_indicator_row: None,
                },
            );
            chrome_buffer_diff(displayed, &sidebar, &mut patch_rows)?;
            copy_chrome_buffer(displayed, &sidebar);
            hits
        };
        if pending.tab_bar_dirty {
            hits.tabs.clear();
            hits.new_tab = Rect::default();
            hits.tab_scroll_left = Rect::default();
            hits.tab_scroll_right = Rect::default();
            let mut bar = Buffer::empty(pending.layout.tab_bar);
            if !bar.area.is_empty() {
                let area = bar.area;
                render::render_tab_bar(
                    &mut bar,
                    area,
                    snapshot,
                    &self.config,
                    &mut self.tab_scroll,
                    &mut self.reveal_focused_tab,
                    None,
                    &mut hits,
                );
                chrome_buffer_diff(displayed, &bar, &mut patch_rows)?;
                copy_chrome_buffer(displayed, &bar);
            }
        } else if !old_hits.tabs.is_empty() || !old_hits.new_tab.is_empty() {
            hits.tabs = std::mem::take(&mut old_hits.tabs);
            hits.new_tab = old_hits.new_tab;
            hits.tab_scroll_left = old_hits.tab_scroll_left;
            hits.tab_scroll_right = old_hits.tab_scroll_right;
        }
        if pending.tab_switched {
            install_pane_hits(
                &mut hits,
                surface,
                pending.layout.pane_surface,
                self.config.mouse_capture,
            );
        } else if !old_hits.panes.is_empty() || !old_hits.pane_splits.is_empty() {
            hits.panes = old_hits.panes;
            hits.pane_splits = old_hits.pane_splits;
        }
        self.hits = hits;
        let retained = self.retained_composition.as_mut()?;
        retained.surface_revision = surface.surface_revision;
        retained.lossy |= patch_rows
            .iter()
            .flat_map(|row| &row.cells)
            .any(|cell| !cell.ratatui_style_is_lossless());
        self.last_composed_at = Some(std::time::Instant::now());
        let cursor =
            super::decoration::projected_cursor(&surface.frame, pending.layout.pane_surface);
        crate::render_prof::event("client_metadata_patch.success");
        Some(surface_patch::ClientComposedSurfacePatch {
            rows: patch_rows,
            cursor,
        })
    }

    // The input batch also has to stay within this modal. This gate covers everything
    // composited below the modal that can independently repaint or change routing.
    pub(super) fn overlay_patch_kind(&self) -> Option<ClientShellOverlayKind> {
        let kind = self.overlay.as_ref()?.kind();
        if self.endpoint_error.is_some()
            || self.config_diagnostic.is_some()
            || self.visible_endpoint_notice.is_some()
            || self.visible_notification.is_some()
            || self.copy_feedback.is_some()
            || !self.endpoint_is_online(&self.active_endpoint_id)
            || self.pending_pane_surface.is_some()
            || self.pane_surface_generation != self.active_snapshot_generation
            || self.popup_pending
            || self.popup_terminal_id.is_some()
            || self.selection.is_some()
            || self.copy_mode.is_some()
            || self.link_hover.is_some()
            || self.workspace_press.is_some()
            || self.tab_press.is_some()
            || self.selection_repaint_deadline.is_some()
            || self.mobile_switcher_suspended
            || !matches!(
                (&self.chrome_drag, kind),
                (None, _)
                    | (
                        Some(ClientChromeDrag::NavigatorScrollbar { .. }),
                        ClientShellOverlayKind::Navigator
                    )
                    | (
                        Some(ClientChromeDrag::HelpScrollbar { .. }),
                        ClientShellOverlayKind::Help
                    )
                    | (
                        Some(ClientChromeDrag::ProductAnnouncementScrollbar { .. }),
                        ClientShellOverlayKind::ProductAnnouncement
                    )
                    | (
                        Some(ClientChromeDrag::ReleaseNotesScrollbar { .. }),
                        ClientShellOverlayKind::ReleaseNotes
                    )
            )
        {
            return None;
        }
        Some(kind)
    }

    fn overlay_view<'a>(
        &'a self,
        overlay: &'a ClientShellOverlay,
        snapshot: &'a ClientShellSnapshot,
    ) -> render::OverlayView<'a> {
        render::OverlayView {
            overlay,
            snapshot,
            endpoints: &self.endpoints,
            active_endpoint_id: &self.active_endpoint_id,
            keybinds: &self.config.keybinds,
            palette: &self.config.palette,
            launcher: self.hits.global_launcher,
        }
    }

    /// Only called for a batch of input handled by an already open overlay.
    pub(crate) fn overlay_patch(
        &mut self,
        cols: u16,
        rows: u16,
    ) -> Option<surface_patch::ClientComposedSurfacePatch> {
        if self.last_composed_size != Some((cols, rows))
            || !self.layout(cols, rows).mobile_header.is_empty()
            || !self.retained_overlay.as_ref()?.stamp.matches(self)
        {
            return None;
        }

        self.refresh_navigator_model();
        let mut retained = self.retained_overlay.take()?;
        let view = self.overlay_view(self.overlay.as_ref()?, self.snapshot.as_deref()?);
        let layout = view.layout(Rect::new(0, 0, cols, rows))?;
        if layout.area.intersection(retained.base.area) != layout.area {
            return None;
        }
        retained
            .scratch
            .content
            .clone_from_slice(&retained.base.content);
        let rendered = view.paint(&mut retained.scratch, layout)?;
        let displayed = self.composition_buffer.as_mut()?;
        let patch = retained.diff(displayed)?;
        if retained.cover != rendered.area {
            // No popup, chrome banner, mode bar, or decorations passed the base gate.
            if !self
                .last_occlusion
                .move_cover(0, retained.cover, rendered.area)
            {
                return None;
            }
            retained.cover = rendered.area;
        }
        for row in &patch {
            let start = buffer_row_start(displayed, row.x, row.y);
            let src = buffer_row_start(&retained.scratch, row.x, row.y);
            let len = row.cells.len();
            displayed.content[start..start + len]
                .swap_with_slice(&mut retained.scratch.content[src..src + len]);
        }
        let cursor = self.hits.install_overlay(retained.stamp.kind, rendered);
        self.clamp_overlay_scroll();
        crate::render_prof::counter(
            "client_overlay_patch.scanned_cells",
            u64::from(retained.base.area.width) * u64::from(retained.base.area.height),
        );
        self.retained_overlay = Some(retained);
        self.last_composed_at = Some(std::time::Instant::now());
        crate::render_prof::event("client_overlay_patch.success");
        Some(surface_patch::ClientComposedSurfacePatch {
            rows: patch,
            cursor,
        })
    }

    fn compose_unavailable(&mut self, cols: u16, rows: u16) -> FrameData {
        let layout = self.layout(cols, rows);
        let mut buffer = Buffer::empty(Rect::new(0, 0, cols, rows));
        buffer.set_style(
            buffer.area,
            Style::default()
                .fg(self.config.palette.text)
                .bg(self.config.palette.panel_bg),
        );
        self.hits = ShellHitMap::default();
        let sidebar = if layout.sidebar.width > 0 {
            layout.sidebar
        } else {
            Rect::new(0, 1, cols, rows.saturating_sub(2))
        };
        let valid_navigation_target = self.mode == ClientShellMode::Navigate
            && self
                .navigate_workspace_id
                .as_ref()
                .is_some_and(|target| self.navigation_target_valid(target));
        let pending_workspace_highlight =
            self.pending_workspace_highlight.as_ref().filter(|pending| {
                self.mode != ClientShellMode::Navigate
                    && pending.target.endpoint_id == self.active_endpoint_id
                    && self.navigation_target_valid(&pending.target)
            });
        // A resize invalidates pane geometry, not the healthy Local workspace chrome.
        let local_snapshot = self.snapshot.as_deref().filter(|_| {
            self.endpoints.len() == 1
                && !self.sidebar_collapsed
                && layout.sidebar.width > 0
                && self.endpoint_status(&self.active_endpoint_id)
                    == Some(ClientEndpointStatus::Online)
        });
        let mut render_state = render::ShellRenderState {
            machine_diagnostics: &self.machine_diagnostics,
            endpoints: &self.endpoints,
            active_endpoint_id: &self.active_endpoint_id,
            collapsed_endpoints: &self.collapsed_endpoints,
            collapsed_groups: &self.collapsed_groups,
            remote_collapsed_groups: &self.remote_collapsed_groups,
            workspace_scroll: &mut self.workspace_scroll,
            agent_scroll: &mut self.agent_scroll,
            tab_scroll: &mut self.tab_scroll,
            reveal_focused_workspace: &mut self.reveal_focused_workspace,
            reveal_focused_tab: &mut self.reveal_focused_tab,
            sidebar_collapsed: false,
            sidebar_section_split: self.sidebar_section_split,
            tab_drag_insert_index: None,
            selected_workspace_id: self
                .navigate_workspace_id
                .as_ref()
                .filter(|_| valid_navigation_target)
                .or_else(|| pending_workspace_highlight.map(|pending| &pending.target)),
            reveal_navigation_workspace: &mut self.reveal_navigation_workspace,
            dragged_workspace_id: None,
            workspace_drop_indicator_row: None,
        };
        if let Some(snapshot) = local_snapshot {
            render::render_sidebar(
                &mut buffer,
                sidebar,
                snapshot,
                &self.config,
                &mut render_state,
                &mut self.hits,
            );
        } else {
            super::endpoint_sidebar::render_expanded(
                &mut buffer,
                sidebar,
                self.snapshot.as_deref(),
                &self.config,
                &mut render_state,
                &mut self.hits,
            );
        }
        if !self.config.mouse_capture {
            self.hits = ShellHitMap::default();
        }
        let message = self.endpoint_error.clone().unwrap_or_else(|| {
            let status = self
                .endpoint_status(&self.active_endpoint_id)
                .unwrap_or(ClientEndpointStatus::Connecting);
            let (_, label, _) = endpoint_status_presentation(status, &self.config.palette);
            format!(
                "{}: {label}. Select a connected machine.",
                self.active_endpoint_label()
            )
        });
        let message_area = if layout.sidebar.width > 0 {
            layout.pane_surface
        } else {
            Rect::new(0, 0, cols, 1)
        };
        if local_snapshot.is_none() || self.endpoint_error.is_some() {
            render::put_text(
                &mut buffer,
                message_area.x,
                message_area.y,
                message_area.width,
                &message,
                Style::default().fg(self.config.palette.overlay0),
            );
        }
        render::render_mode_bar(
            &mut buffer,
            Rect::new(0, 0, cols, rows),
            self.mode,
            None,
            self.endpoint_error.as_deref(),
            false,
            &self.config.keybinds,
            &self.config.palette,
        );
        if let Some(notice) = &self.visible_endpoint_notice {
            self.hits.notification_toast = endpoint_notices::render_notice(
                &mut buffer,
                Rect::new(0, 0, cols, rows),
                notice,
                1,
                &self.config.palette,
            );
        }
        FrameData::from_ratatui_buffer_with_hyperlinks(&buffer, None, &[])
    }

    pub(crate) fn compose_after_snapshot(
        &mut self,
        cols: u16,
        rows: u16,
    ) -> Option<crate::client::frame_output::ComposedFrame> {
        if self.last_composed_size == Some((cols, rows))
            && self.pending_metadata_patch.as_ref().is_some_and(|patch| {
                self.pane_surface
                    .as_ref()
                    .is_some_and(|surface| surface.projection_revision != patch.revision)
            })
        {
            // A snapshot alone does not request a full redraw. Keep the baseline
            // for its matching surface; active hit targets have been cleared.
            return None;
        }
        self.compose(cols, rows)
    }

    pub(crate) fn compose(
        &mut self,
        cols: u16,
        rows: u16,
    ) -> Option<crate::client::frame_output::ComposedFrame> {
        // A full redraw invalidates retained chrome even when we must wait for
        // a coherent snapshot/surface pair before drawing it.
        self.pending_metadata_patch = None;
        self.last_composed_at = Some(std::time::Instant::now());
        self.selection_repaint_deadline = None;
        self.retained_composition = None;
        self.retained_overlay = None;
        if self.last_composed_size != Some((cols, rows)) && self.mode == ClientShellMode::Navigate {
            self.reveal_navigation_workspace = true;
            self.reveal_mobile_workspace = true;
        }
        self.last_composed_size = Some((cols, rows));
        self.refresh_navigator_model();
        let valid_navigation_target = self.mode == ClientShellMode::Navigate
            && self
                .navigate_workspace_id
                .as_ref()
                .is_some_and(|target| self.navigation_target_valid(target));
        let pending_workspace_highlight =
            self.pending_workspace_highlight.as_ref().filter(|pending| {
                self.mode != ClientShellMode::Navigate
                    && pending.target.endpoint_id == self.active_endpoint_id
                    && self.navigation_target_valid(&pending.target)
            });
        if self.snapshot.is_none() || self.pane_surface.is_none() {
            return Some(self.compose_unavailable(cols, rows).into());
        }
        let snapshot = self.snapshot.as_deref()?;
        // Do not compose a retained surface while waiting for its matching snapshot or
        // connection generation.
        if self.pending_pane_surface.is_some()
            || self.pane_surface_generation != self.active_snapshot_generation
        {
            return None;
        }
        let surface = self.pane_surface.as_ref()?;
        if snapshot.revision != surface.projection_revision {
            return None;
        }
        let layout = self.layout(cols, rows);
        if self.last_tab_bar_width != Some(layout.tab_bar.width) {
            self.last_tab_bar_width = Some(layout.tab_bar.width);
            self.reveal_focused_tab = true;
        }
        let tab_drag_insert_index = match &self.chrome_drag {
            Some(ClientChromeDrag::Tab { insert_index, .. }) => *insert_index,
            _ => None,
        };
        let (dragged_workspace_id, workspace_drop_indicator_row) = match &self.chrome_drag {
            Some(ClientChromeDrag::Workspace {
                source_workspace_id,
                target,
            }) => (
                Some(source_workspace_id.as_str()),
                target.as_ref().map(|(_, row)| *row),
            ),
            _ => (None, None),
        };
        let screen = Rect::new(0, 0, cols, rows);
        let mut buffer = self
            .composition_buffer
            .take()
            .unwrap_or_else(|| Buffer::empty(screen));
        buffer.resize(screen);
        buffer.reset();
        self.hits = render::render_shell(
            &mut buffer,
            layout,
            snapshot,
            &self.config,
            render::ShellRenderState {
                machine_diagnostics: &self.machine_diagnostics,
                endpoints: &self.endpoints,
                active_endpoint_id: &self.active_endpoint_id,
                collapsed_endpoints: &self.collapsed_endpoints,
                collapsed_groups: &self.collapsed_groups,
                remote_collapsed_groups: &self.remote_collapsed_groups,
                workspace_scroll: &mut self.workspace_scroll,
                agent_scroll: &mut self.agent_scroll,
                tab_scroll: &mut self.tab_scroll,
                reveal_focused_workspace: &mut self.reveal_focused_workspace,
                reveal_focused_tab: &mut self.reveal_focused_tab,
                sidebar_collapsed: self.sidebar_collapsed,
                sidebar_section_split: self.sidebar_section_split,
                tab_drag_insert_index,
                selected_workspace_id: self
                    .navigate_workspace_id
                    .as_ref()
                    .filter(|_| valid_navigation_target)
                    .or_else(|| pending_workspace_highlight.map(|pending| &pending.target)),
                reveal_navigation_workspace: &mut self.reveal_navigation_workspace,
                dragged_workspace_id,
                workspace_drop_indicator_row,
            },
        );
        install_pane_hits(
            &mut self.hits,
            surface,
            layout.pane_surface,
            self.config.mouse_capture,
        );
        let mode_bar_area = if layout.mobile_header.is_empty()
            && self.config.tab_bar_position == TabBarPositionConfig::Bottom
            && !layout.tab_bar.is_empty()
        {
            layout.tab_bar
        } else {
            layout.pane_surface
        };
        let mobile_navigate_panel = !layout.mobile_header.is_empty()
            && self.mode == ClientShellMode::Navigate
            && self.endpoint_error.is_none();
        let retain = self.simple_composition();
        let mode_bar_base = (retain
            && self.mode == ClientShellMode::Copy
            && !mode_bar_area.is_empty())
        .then(|| {
            let area = Rect::new(
                mode_bar_area.x,
                mode_bar_area.bottom() - 1,
                mode_bar_area.width,
                1,
            );
            let start = usize::from(area.y) * usize::from(cols) + usize::from(area.x);
            Buffer {
                area,
                content: buffer.content[start..start + usize::from(area.width)].to_vec(),
            }
        });
        let mode_bar = if mobile_navigate_panel || self.overlay.is_some() {
            None
        } else {
            render::render_mode_bar(
                &mut buffer,
                mode_bar_area,
                self.mode,
                self.copy_mode.as_ref(),
                self.endpoint_error.as_deref(),
                snapshot.update_available.is_some(),
                &self.config.keybinds,
                &self.config.palette,
            )
        };
        if mode_bar == Some(layout.tab_bar) {
            self.hits.tabs.clear();
            self.hits.new_tab = Rect::default();
            self.hits.tab_scroll_left = Rect::default();
            self.hits.tab_scroll_right = Rect::default();
        }
        let mut frame = FrameData::from_ratatui_buffer_with_hyperlinks(&buffer, None, &[]);
        let mode_bar_cells = mode_bar.map(|bar| {
            let start = usize::from(bar.y) * usize::from(frame.width) + usize::from(bar.x);
            frame.cells[start..start + usize::from(bar.width)].to_vec()
        });
        blit_pane_surface(&mut frame, &surface.frame, layout.pane_surface);
        restore_mode_bar(&mut frame, mode_bar, mode_bar_cells.as_deref());
        let mut occlusion = crate::kitty_graphics::surface::Occlusion::default();
        let decorations = Decorations::collect(self, screen, None);
        let mut buffered = false;
        let mut pending_popup = None;
        if decorations.normalize {
            let composed = start_buffered(&mut buffer, &frame, &mut buffered);
            decorations.draw(composed, &DecorationStyles::new(self), &mut occlusion);
            restore_buffer_bar(composed, mode_bar, mode_bar_cells.as_deref());
        } else {
            decorations.draw_raw_links(&mut frame, &mut occlusion);
            restore_mode_bar(&mut frame, mode_bar, mode_bar_cells.as_deref());
        }
        if self.mode == ClientShellMode::Copy {
            frame.cursor = None;
        }
        self.hits.notification_toast = Rect::default();
        let has_config_diagnostic = self.config_diagnostic.is_some();
        let active_lifecycle = self
            .endpoints
            .iter()
            .find(|endpoint| endpoint.endpoint_id == self.active_endpoint_id)
            .filter(|endpoint| endpoint.status != ClientEndpointStatus::Online)
            .map(|endpoint| (endpoint.label.as_str(), endpoint.status));
        if has_config_diagnostic
            || active_lifecycle.is_some()
            || self.visible_endpoint_notice.is_some()
            || self.visible_notification.is_some()
        {
            let composed = start_buffered(&mut buffer, &frame, &mut buffered);
            if let Some(diagnostic) = self.config_diagnostic.as_deref() {
                let diagnostic_area = if layout.mobile_header.is_empty() {
                    Rect::new(0, 0, cols, rows)
                } else {
                    layout.pane_surface
                };
                crate::ui::render_config_diagnostic_buffer(
                    composed,
                    diagnostic_area,
                    diagnostic,
                    &self.config.palette,
                    |rect| occlusion.cover(rect),
                );
            }
            let lifecycle_offset = active_lifecycle.as_ref().map_or(0, |(label, status)| {
                occlusion.cover(endpoint_notices::render_lifecycle_banner(
                    composed,
                    Rect::new(0, 0, cols, rows),
                    label,
                    *status,
                    u16::from(has_config_diagnostic) + layout.mobile_header.height,
                    &self.config.palette,
                ));
                1
            });
            if let Some(notice) = self.visible_endpoint_notice.as_ref() {
                self.hits.notification_toast = if layout.mobile_header.is_empty() {
                    endpoint_notices::render_notice(
                        composed,
                        Rect::new(0, 0, cols, rows),
                        notice,
                        u16::from(has_config_diagnostic) + lifecycle_offset,
                        &self.config.palette,
                    )
                } else {
                    endpoint_notices::render_mobile_banner(
                        composed,
                        Rect::new(0, 0, cols, rows),
                        notice,
                        has_config_diagnostic || lifecycle_offset > 0,
                        &self.config.palette,
                    )
                };
            } else if let Some(notification) = self.visible_notification.as_ref() {
                self.hits.notification_toast = if layout.mobile_header.is_empty() {
                    notifications::render_visible_notification(
                        composed,
                        Rect::new(0, 0, cols, rows),
                        notification,
                        self.config.toast_position,
                        u16::from(has_config_diagnostic) + lifecycle_offset,
                        &self.config.palette,
                    )
                } else {
                    notifications::render_mobile_notification_banner(
                        composed,
                        Rect::new(0, 0, cols, rows),
                        notification,
                        has_config_diagnostic || lifecycle_offset > 0,
                        &self.config.palette,
                    )
                };
            }
            occlusion.cover(self.hits.notification_toast);
            checkpoint_links(&mut frame, composed);
        }
        if let Some(feedback) = self.copy_feedback.as_ref() {
            let composed = start_buffered(&mut buffer, &frame, &mut buffered);
            let base_offset = u16::from(has_config_diagnostic);
            let feedback_area = if layout.mobile_header.is_empty() {
                layout.pane_surface
            } else {
                Rect::new(0, 0, cols, rows)
            };
            let offset = crate::ui::copy_feedback_offset_for_toast(
                feedback_area,
                feedback,
                base_offset,
                self.config.clipboard_toast_position,
                self.hits.notification_toast,
            );
            occlusion.cover(crate::ui::render_copy_feedback_buffer(
                composed,
                feedback_area,
                feedback,
                offset,
                self.config.clipboard_toast_position,
                &self.config.palette,
            ));
            checkpoint_links(&mut frame, composed);
        }
        self.hits.popup = None;
        if let Some(popup) = surface.popup.as_deref() {
            let width = popup.width.map(client_popup_size);
            let height = popup.height.map(client_popup_size);
            if let Some(geometry) =
                crate::popup_size::resolve_popup_geometry(width, height, layout.pane_surface)
            {
                occlusion.start_popup(geometry.outer);
                let composed = start_buffered(&mut buffer, &frame, &mut buffered);
                let block = ratatui::widgets::Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .border_style(ratatui::style::Style::default().fg(self.config.palette.accent))
                    .title(popup.title.as_str())
                    .style(ratatui::style::Style::default().bg(self.config.palette.panel_bg));
                ratatui::widgets::Widget::render(ratatui::widgets::Clear, geometry.outer, composed);
                ratatui::widgets::Widget::render(block, geometry.outer, composed);
                pending_popup = Some((&popup.frame, geometry.inner));
                self.hits.popup = Some(PaneHit {
                    rect: geometry.outer,
                    inner_rect: geometry.inner,
                    scrollbar_rect: None,
                    scroll: None,
                    pane_id: popup.terminal_id.clone(),
                    popup: true,
                    mouse_reporting: popup.mouse_reporting,
                    sgr_pixel_mouse: popup.sgr_pixel_mouse,
                    pixel_width: popup.pixel_width,
                    pixel_height: popup.pixel_height,
                });
            }
        }
        if !layout.mobile_header.is_empty()
            && self.mode == ClientShellMode::Navigate
            && self.overlay.is_none()
        {
            let composed = start_buffered(&mut buffer, &frame, &mut buffered);
            apply_popup_to_buffer(&mut frame, composed, &mut pending_popup);
            occlusion.cover(composed.area);
            super::mobile::render_mobile_switcher(
                composed,
                Rect::new(0, 0, cols, rows),
                snapshot,
                &self.endpoints,
                &self.active_endpoint_id,
                &self.config,
                self.navigate_workspace_id
                    .as_ref()
                    .filter(|_| valid_navigation_target),
                &mut self.mobile_switcher_scroll,
                &mut self.reveal_mobile_workspace,
                &mut self.hits,
            );
            if let Some((label, status)) = active_lifecycle.as_ref() {
                let _ = endpoint_notices::render_lifecycle_banner(
                    composed,
                    Rect::new(0, 0, cols, rows),
                    label,
                    *status,
                    2,
                    &self.config.palette,
                );
            }
            if let Some(notice) = self.visible_endpoint_notice.as_ref() {
                self.hits.notification_toast = endpoint_notices::render_mobile_banner(
                    composed,
                    Rect::new(0, 0, cols, rows),
                    notice,
                    active_lifecycle.is_some(),
                    &self.config.palette,
                );
            }
            frame.cursor = None;
            checkpoint_links(&mut frame, composed);
            self.hits.panes.clear();
            self.hits.pane_splits.clear();
            self.hits.popup = None;
        }
        if let Some(bar) = mode_bar {
            occlusion.cover(bar);
        }
        if let Some(overlay) = self.overlay.as_ref() {
            let composed = start_buffered(&mut buffer, &frame, &mut buffered);
            apply_popup_to_buffer(&mut frame, composed, &mut pending_popup);
            let view = self.overlay_view(overlay, snapshot);
            let overlay_layout = view.layout(screen)?;
            render::dim_overlay_backdrop(composed, overlay);
            let retained = self
                .overlay_patch_kind()
                .filter(|_| {
                    layout.mobile_header.is_empty()
                    && self.hits.popup.is_none()
                    // Keep the full path for layouts where narrow widgets clip content.
                    && cols >= 48
                    && rows >= 16
                })
                .map(|kind| {
                    let rect = overlay_layout.retained_area;
                    // Include one cell beyond either edge for wide glyph invalidation.
                    let left = rect.x.saturating_sub(1);
                    let right = rect.right().saturating_add(1).min(screen.right());
                    let area = Rect::new(left, rect.y, right - left, rect.height);
                    let stamp = OverlayBase {
                        kind,
                        mode: self.mode,
                        snapshot_revision: snapshot.revision,
                        surface_revision: surface.surface_revision,
                        generation: self.active_snapshot_generation,
                        palette: self.config.palette.clone(),
                        active_endpoint: self.active_endpoint_id.clone(),
                        endpoints: self
                            .endpoints
                            .iter()
                            .map(|endpoint| {
                                (
                                    endpoint.endpoint_id.clone(),
                                    endpoint.status,
                                    endpoint.navigator_snapshot_epoch(),
                                    endpoint.label.clone(),
                                )
                            })
                            .collect(),
                    };
                    bound_overlay_hyperlinks(&mut frame);
                    let base = copy_buffer_region(composed, area);
                    let links = copy_overlay_hyperlinks(&frame, &base);
                    (stamp, base, links)
                });
            let rendered = view.paint(composed, overlay_layout)?;
            occlusion.cover(rendered.area);
            if let Some((stamp, base, base_hyperlinks)) = retained {
                self.retained_overlay = Some(RetainedOverlay {
                    stamp,
                    scratch: Buffer::empty(base.area),
                    base,
                    base_hyperlinks,
                    cover: rendered.area,
                    #[cfg(test)]
                    cells_visited: 0,
                });
            }
            frame.cursor = self.hits.install_overlay(overlay.kind(), rendered);
        }
        if buffered {
            if frame.hyperlinks.is_empty() || self.retained_overlay.is_some() {
                for (target, source) in frame.cells.iter_mut().zip(&buffer.content) {
                    if target.symbol.as_str() != source.symbol() {
                        target.symbol = source.symbol().into();
                        target.hyperlink = None;
                    }
                    target.write_ratatui_style(source);
                    target.skip = source.skip;
                }
            } else {
                frame.replace_from_ratatui_buffer_preserving_effects(&buffer, frame.cursor.clone());
            }
        }
        if let Some((popup, inner)) = pending_popup {
            blit_pane_surface(&mut frame, popup, inner);
        }
        restore_mode_bar(&mut frame, mode_bar, mode_bar_cells.as_deref());
        self.composition_buffer = Some(buffer);
        if retain {
            self.retained_composition = Some(RetainedComposition {
                mode: self.mode,
                surface_revision: surface.surface_revision,
                decorations,
                mode_bar: mode_bar_base
                    .zip(mode_bar_cells)
                    .zip(self.copy_mode.as_ref())
                    .map(|((base, cells), copy)| RetainedModeBar::new(base, cells, copy)),
                lossy: surface
                    .frame
                    .cells
                    .iter()
                    .any(|cell| !cell.ratatui_style_is_lossless()),
                linked: !surface.frame.hyperlinks.is_empty(),
            });
        }
        self.clamp_overlay_scroll();
        if self.endpoint_status(&self.active_endpoint_id) != Some(ClientEndpointStatus::Online) {
            frame.cursor = None;
            self.hits.panes.clear();
            self.hits.pane_splits.clear();
            self.hits.popup = None;
        }
        let graphics = self.compose_graphics(layout, &occlusion);
        self.last_occlusion = occlusion;
        Some(crate::client::frame_output::ComposedFrame { frame, graphics })
    }
}

fn client_popup_size(size: crate::protocol::ClientShellPopupSize) -> crate::popup_size::PopupSize {
    match size {
        crate::protocol::ClientShellPopupSize::Cells(cells) => {
            crate::popup_size::PopupSize::Cells(cells)
        }
        crate::protocol::ClientShellPopupSize::Percent(percent) => {
            crate::popup_size::PopupSize::Percent(percent)
        }
    }
}
