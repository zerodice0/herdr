use super::*;
use crate::kitty_graphics::surface::Occlusion;
use crate::protocol::{CellData, CursorState, PaneSurfacePatchRow};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layer {
    Search,
    Selection,
    CurrentMatch,
    Link,
    Cursor,
}

#[derive(PartialEq, Eq)]
struct SearchKey {
    revision: u64,
    area: Rect,
    top: u32,
    current: Option<usize>,
}

struct SearchSpans {
    key: SearchKey,
    draw: [Vec<Rect>; 2],
    sorted: [Vec<Rect>; 2],
}

fn rect_key(rect: Rect) -> (u16, u16, u16) {
    (rect.y, rect.x, rect.width)
}

impl SearchSpans {
    fn new(key: SearchKey, copy: &ClientCopyModeState) -> Self {
        let mut draw = [Vec::new(), Vec::new()];
        let bottom = key
            .top
            .saturating_add(u32::from(key.area.height.saturating_sub(1)));
        for (index, text_match) in copy.search_matches.iter().enumerate() {
            let spans = &mut draw[usize::from(copy.search_current == Some(index))];
            for row in text_match.start.row.max(key.top)..=text_match.end.row.min(bottom) {
                let start = if row == text_match.start.row {
                    text_match.start.col
                } else {
                    0
                };
                let end = if row == text_match.end.row {
                    text_match.end.col.saturating_add(1)
                } else {
                    key.area.width
                };
                let width = end.min(key.area.width).saturating_sub(start);
                if width > 0 {
                    spans.push(Rect::new(
                        key.area.x.saturating_add(start),
                        key.area.y.saturating_add((row - key.top) as u16),
                        width,
                        1,
                    ));
                }
            }
        }
        let mut sorted = draw.clone();
        for layer in &mut sorted {
            layer.sort_unstable_by_key(|&rect| rect_key(rect));
            layer.dedup();
        }
        Self { key, draw, sorted }
    }
}

#[derive(Default)]
pub(super) struct Decorations {
    selection: [Rect; 3],
    selection_order: Option<std::cmp::Ordering>,
    search: Option<Arc<SearchSpans>>,
    link: Vec<Rect>,
    cursor: Rect,
    pub(super) normalize: bool,
}

pub(super) struct PatchRowDecorations<'a> {
    y: u16,
    selection: &'a [Rect],
    search: [&'a [Rect]; 2],
    link: &'a [Rect],
    cursor: Rect,
}

impl PatchRowDecorations<'_> {
    fn spans(&self) -> impl Iterator<Item = &Rect> {
        self.selection
            .iter()
            .chain(self.search.into_iter().flatten())
            .chain(self.link)
            .chain(std::iter::once(&self.cursor))
    }

    pub(super) fn contains(&self, x: u16) -> bool {
        self.spans().any(|&rect| contains(rect, (x, self.y)))
    }
}

impl Decorations {
    pub(super) fn collect(state: &ClientShellState, area: Rect, previous: Option<&Self>) -> Self {
        let selection = state
            .selection
            .as_ref()
            .filter(|selection| selection.is_visible());
        let copy_mode = state.copy_mode.as_ref();
        let mut result = Self {
            normalize: selection.is_some()
                || copy_mode.is_some_and(|copy| !copy.search_matches.is_empty()),
            link: state.link_hover_rects(area).collect(),
            ..Self::default()
        };
        let copy_hit = copy_mode.and_then(|copy| {
            state
                .hits
                .panes
                .iter()
                .enumerate()
                .find(|(_, hit)| hit.pane_id == copy.pane_id && copy_surface_coherent(copy, hit))
                .map(|(index, hit)| (copy, index, hit))
        });
        if let Some((copy, _, hit)) = copy_hit {
            let top = copy_viewport_top(copy);
            if !copy.search_matches.is_empty() && !hit.inner_rect.is_empty() {
                let key = SearchKey {
                    revision: state.copy_decoration_search_revision,
                    area: hit.inner_rect,
                    top,
                    current: copy.search_current,
                };
                let old = previous
                    .and_then(|old| old.search.as_ref())
                    .filter(|old| old.key == key);
                result.search =
                    Some(old.map_or_else(|| Arc::new(SearchSpans::new(key, copy)), Arc::clone));
            }
            if state.mode == ClientShellMode::Copy {
                let row = copy.cursor.row.saturating_sub(top);
                let x = hit.inner_rect.x.saturating_add(copy.cursor.col);
                let y = hit.inner_rect.y.saturating_add(row as u16);
                if row < u32::from(hit.inner_rect.height)
                    && copy.cursor.col < hit.inner_rect.width
                    && x < area.right()
                    && y < area.bottom()
                {
                    result.normalize = true;
                    result.cursor = Rect::new(x, y, 1, 1);
                }
            }
        }
        if let Some((selection, index, hit)) = selection.and_then(|selection| {
            state
                .hits
                .panes
                .iter()
                .enumerate()
                .find(|(_, hit)| hit.pane_id == selection.pane_id)
                .map(|(index, hit)| (selection, index, hit))
        }) {
            if copy_mode
                .filter(|copy| copy.pane_id == hit.pane_id)
                .is_none_or(|copy| copy_surface_coherent(copy, hit))
            {
                result.selection = selection.visible_rects(hit.inner_rect, hit.scroll);
                result.selection_order = copy_hit.map(|(_, copy_index, _)| index.cmp(&copy_index));
            }
        }
        result
    }

    fn spans(&self) -> impl Iterator<Item = (Layer, Rect)> + '_ {
        let selection = self
            .selection
            .iter()
            .copied()
            .filter(|rect| !rect.is_empty())
            .map(|rect| (Layer::Selection, rect));
        let search = self.search.as_deref().map_or([&[][..], &[][..]], |search| {
            [&search.draw[0][..], &search.draw[1][..]]
        });
        let order = self.selection_order.unwrap_or(std::cmp::Ordering::Equal);
        selection
            .clone()
            .filter(move |_| order.is_lt())
            .chain(search[0].iter().copied().map(|rect| (Layer::Search, rect)))
            .chain(selection.clone().filter(move |_| order.is_eq()))
            .chain(
                search[1]
                    .iter()
                    .copied()
                    .map(|rect| (Layer::CurrentMatch, rect)),
            )
            .chain(selection.filter(move |_| order.is_gt()))
            .chain(self.link.iter().copied().map(|rect| (Layer::Link, rect)))
            .chain((!self.cursor.is_empty()).then_some((Layer::Cursor, self.cursor)))
    }

    fn search_unchanged(&self, old: &Self) -> bool {
        match (&self.search, &old.search) {
            (Some(new), Some(old)) => Arc::ptr_eq(new, old),
            (None, None) => true,
            _ => false,
        }
    }

    pub(super) fn draw(
        &self,
        buffer: &mut Buffer,
        styles: &DecorationStyles,
        occlusion: &mut Occlusion,
    ) {
        for (layer, rect) in self.spans() {
            occlusion.cover(rect);
            let style = styles.get(layer);
            buffer.set_style(rect, style);
        }
    }

    pub(super) fn draw_raw_links(&self, frame: &mut FrameData, occlusion: &mut Occlusion) {
        for &rect in &self.link {
            occlusion.cover(rect);
            let start = usize::from(rect.y) * usize::from(frame.width) + usize::from(rect.x);
            for cell in &mut frame.cells[start..start + usize::from(rect.width)] {
                cell.modifier |= Modifier::UNDERLINED.bits();
            }
        }
    }

    fn occlusion(&self, popup: Option<&PaneHit>, bar: Option<Rect>) -> Occlusion {
        let mut occlusion = Occlusion::default();
        for (_, rect) in self.spans() {
            occlusion.cover(rect);
        }
        if let Some(popup) = popup {
            occlusion.start_popup(popup.rect);
        }
        if let Some(bar) = bar {
            occlusion.cover(bar);
        }
        occlusion
    }

    pub(super) fn for_patch_row(&self, row: Rect) -> Option<PatchRowDecorations<'_>> {
        let search = self.search.as_ref().map_or([&[][..]; 2], |search| {
            std::array::from_fn(|layer| {
                let rects = &search.sorted[layer];
                let at_or_below = &rects[rects.partition_point(|rect| rect.y < row.y)..];
                &at_or_below[..at_or_below.partition_point(|rect| rect.y == row.y)]
            })
        });
        let spans = PatchRowDecorations {
            y: row.y,
            selection: &self.selection,
            search,
            link: &self.link,
            cursor: self.cursor,
        };
        let touches_span = spans.spans().any(|rect| rect.intersects(row));
        touches_span.then_some(spans)
    }

    pub(super) fn paint_cell(
        &self,
        source: &CellData,
        x: u16,
        y: u16,
        styles: Option<&DecorationStyles>,
    ) -> CellData {
        let mut result = source.clone();
        let Some(styles) = styles else {
            if self.link.iter().any(|&rect| contains(rect, (x, y))) {
                result.modifier |= Modifier::UNDERLINED.bits();
            }
            return result;
        };
        let mut cell = ratatui::buffer::Cell::default();
        source.copy_ratatui_style(&mut cell);
        let matches = |kind: usize| {
            self.search.as_ref().is_some_and(|search| {
                let rects = &search.sorted[kind];
                rects[rects.partition_point(|rect| rect.y < y)..]
                    .iter()
                    .take_while(|rect| rect.y == y)
                    .any(|&rect| contains(rect, (x, y)))
            })
        };
        let selected = self.selection.iter().any(|&rect| contains(rect, (x, y)));
        let order = self.selection_order.unwrap_or(std::cmp::Ordering::Equal);
        if selected && order.is_lt() {
            cell.set_style(styles.get(Layer::Selection));
        }
        if matches(0) {
            cell.set_style(styles.get(Layer::Search));
        }
        if selected && order.is_eq() {
            cell.set_style(styles.get(Layer::Selection));
        }
        if matches(1) {
            cell.set_style(styles.get(Layer::CurrentMatch));
        }
        if selected && order.is_gt() {
            cell.set_style(styles.get(Layer::Selection));
        }
        if self.link.iter().any(|&rect| contains(rect, (x, y))) {
            cell.set_style(styles.get(Layer::Link));
        }
        if contains(self.cursor, (x, y)) {
            cell.set_style(styles.get(Layer::Cursor));
        }
        result.write_ratatui_style(&cell);
        result
    }

    fn dirty_rows(&self, previous: &Self) -> Vec<(u16, u16, u16)> {
        let mut rows = Vec::new();
        if self.selection != previous.selection {
            // Subtract before enumerating rows: dragging the endpoint of a large selection
            // should not visit its unchanged interior.
            for (source, covers) in [
                (&previous.selection, &self.selection),
                (&self.selection, &previous.selection),
            ] {
                for &rect in source {
                    extend_uncovered_rows(&mut rows, rect, covers);
                }
            }
        }
        if !self.search_unchanged(previous) {
            for i in 0..2 {
                let old = previous
                    .search
                    .as_ref()
                    .map_or(&[][..], |search| search.sorted[i].as_slice());
                let new = self
                    .search
                    .as_ref()
                    .map_or(&[][..], |search| search.sorted[i].as_slice());
                for (from, against) in [(old, new), (new, old)] {
                    let mut matching = against.iter().peekable();
                    for &rect in from {
                        while matching
                            .peek()
                            .is_some_and(|other| rect_key(**other) < rect_key(rect))
                        {
                            matching.next();
                        }
                        if matching.peek().is_none_or(|other| **other != rect) {
                            extend_rows(&mut rows, rect);
                        }
                    }
                }
            }
        }
        if self.link != previous.link {
            for &rect in previous.link.iter().chain(&self.link) {
                extend_rows(&mut rows, rect);
            }
        }
        if self.cursor != previous.cursor {
            for rect in [previous.cursor, self.cursor] {
                extend_rows(&mut rows, rect);
            }
        }
        rows.sort_unstable();
        rows
    }
}

fn extend_rows(rows: &mut Vec<(u16, u16, u16)>, rect: Rect) {
    rows.extend((rect.y..rect.bottom()).map(|y| (y, rect.x, rect.right())));
}

fn extend_uncovered_rows(rows: &mut Vec<(u16, u16, u16)>, rect: Rect, covers: &[Rect]) {
    if rect.is_empty() {
        return;
    }
    let Some((cover, rest)) = covers.split_first() else {
        extend_rows(rows, rect);
        return;
    };
    let overlap = rect.intersection(*cover);
    if overlap.is_empty() {
        extend_uncovered_rows(rows, rect, rest);
        return;
    }
    for piece in [
        Rect::new(rect.x, rect.y, rect.width, overlap.y - rect.y),
        Rect::new(
            rect.x,
            overlap.bottom(),
            rect.width,
            rect.bottom() - overlap.bottom(),
        ),
        Rect::new(rect.x, overlap.y, overlap.x - rect.x, overlap.height),
        Rect::new(
            overlap.right(),
            overlap.y,
            rect.right() - overlap.right(),
            overlap.height,
        ),
    ] {
        extend_uncovered_rows(rows, piece, rest);
    }
}

pub(super) struct DecorationStyles([Style; 5]);

impl DecorationStyles {
    pub(super) fn new(state: &ClientShellState) -> Self {
        let palette = &state.config.palette;
        Self([
            Style::default().fg(palette.text).bg(palette.surface1),
            crate::ui::automatic_selection_style(palette, state.host_theme),
            Style::default()
                .fg(palette.accent_foreground())
                .bg(palette.accent)
                .add_modifier(Modifier::BOLD),
            Style::default().add_modifier(Modifier::UNDERLINED),
            Style::default()
                .fg(match palette.panel_bg {
                    ratatui::style::Color::Reset => palette.surface_dim,
                    color => color,
                })
                .bg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ])
    }

    fn get(&self, layer: Layer) -> Style {
        self.0[layer as usize]
    }
}

fn copy_viewport_top(copy: &ClientCopyModeState) -> u32 {
    copy.max_offset_from_bottom
        .saturating_sub(copy.offset_from_bottom)
        .min(u32::MAX as usize) as u32
}

pub(super) fn copy_surface_coherent(copy: &ClientCopyModeState, hit: &PaneHit) -> bool {
    copy.geometry == (hit.inner_rect.width, hit.inner_rect.height)
        && hit.scroll.is_some_and(|scroll| {
            scroll.offset_from_bottom == copy.offset_from_bottom
                && scroll.max_offset_from_bottom == copy.max_offset_from_bottom
        })
}

#[derive(PartialEq, Eq)]
struct CopyStatus {
    prompt: Option<ClientCopySearchPrompt>,
    selecting: bool,
    query_present: bool,
    counter: Option<(u64, u64)>,
}

impl CopyStatus {
    fn new(copy: &ClientCopyModeState) -> Self {
        Self {
            prompt: copy.search_prompt.clone(),
            selecting: copy.selection.is_some(),
            query_present: !copy.search_query.is_empty(),
            counter: copy
                .search_current_global
                .map(|current| (current, copy.search_total)),
        }
    }
}

pub(super) struct RetainedModeBar {
    pub(super) base: Buffer,
    pub(super) cells: Vec<CellData>,
    status: CopyStatus,
}

impl RetainedModeBar {
    pub(super) fn new(base: Buffer, cells: Vec<CellData>, copy: &ClientCopyModeState) -> Self {
        Self {
            base,
            cells,
            status: CopyStatus::new(copy),
        }
    }
}

pub(super) struct RetainedComposition {
    pub(super) mode: ClientShellMode,
    pub(super) surface_revision: u64,
    pub(super) decorations: Decorations,
    pub(super) mode_bar: Option<RetainedModeBar>,
    pub(super) lossy: bool,
    pub(super) linked: bool,
}

impl RetainedComposition {
    pub(super) fn bar(&self) -> Option<Rect> {
        self.mode_bar.as_ref().map(|bar| bar.base.area)
    }
}

pub(super) fn projected_cursor(source: &FrameData, area: Rect) -> Option<CursorState> {
    source
        .cursor
        .as_ref()
        .filter(|cursor| {
            cursor.x < area.width.min(source.width) && cursor.y < area.height.min(source.height)
        })
        .map(|cursor| CursorState {
            x: area.x + cursor.x,
            y: area.y + cursor.y,
            visible: cursor.visible,
            shape: cursor.shape,
        })
}

impl ClientShellState {
    pub(super) fn simple_composition(&self) -> bool {
        matches!(self.mode, ClientShellMode::Terminal | ClientShellMode::Copy)
            && self.overlay.is_none()
            && self.endpoint_error.is_none()
            && self.config_diagnostic.is_none()
            && self.visible_endpoint_notice.is_none()
            && self.visible_notification.is_none()
            && self.copy_feedback.is_none()
            && self.endpoint_is_online(&self.active_endpoint_id)
            && self.pending_pane_surface.is_none()
            && self.pane_surface_generation == self.active_snapshot_generation
            && self.chrome_drag.is_none()
            && !self.mobile_switcher_suspended
    }

    pub(super) fn retained_cursor(
        &self,
        surface: &PaneSurfaceFrame,
        area: Rect,
        bar: Option<Rect>,
    ) -> Option<CursorState> {
        let cursor =
            if let Some((popup, hit)) = surface.popup.as_deref().zip(self.hits.popup.as_ref()) {
                projected_cursor(&popup.frame, hit.inner_rect)
            } else if self.mode == ClientShellMode::Copy {
                None
            } else {
                projected_cursor(&surface.frame, area)
            };
        cursor.filter(|cursor| bar.is_none_or(|bar| bar.y != cursor.y))
    }

    pub(crate) fn decoration_patch(
        &mut self,
        cols: u16,
        rows: u16,
    ) -> Option<surface_patch::ClientComposedSurfacePatch> {
        if self.last_composed_size != Some((cols, rows)) || !self.simple_composition() {
            return None;
        }
        let surface = self.pane_surface.as_ref()?;
        let previous = self.retained_composition.as_ref()?;
        if previous.mode != self.mode
            || previous.surface_revision != surface.surface_revision
            || self.snapshot.as_ref()?.revision != surface.projection_revision
        {
            return None;
        }
        let screen = Rect::new(0, 0, cols, rows);
        let area = self.layout(cols, rows).pane_surface;
        let next = Decorations::collect(self, screen, Some(&previous.decorations));
        let popup = self.hits.popup.as_ref();
        let bar = previous.bar();
        let normalize = next.normalize || popup.is_some();
        // Normalization can change untouched cells or reindex links across the entire frame.
        if (previous.linked && (normalize || previous.decorations.normalize))
            || (next.normalize != previous.decorations.normalize
                && popup.is_none()
                && previous.lossy)
        {
            return None;
        }
        let styles = normalize.then(|| DecorationStyles::new(self));
        let mut patch_rows = Vec::new();
        let mut last = None;
        for (y, start, end) in next.dirty_rows(&previous.decorations) {
            if bar.is_some_and(|bar| bar.y == y && start >= bar.x && end <= bar.right()) {
                continue;
            }
            let start = if let Some((_, last_end)) = last.filter(|&(last_y, _)| last_y == y) {
                start.max(last_end)
            } else {
                start
            };
            if start >= end {
                continue;
            }
            last = Some((y, end));
            for x in start..end {
                if popup.is_some_and(|popup| contains(popup.rect, (x, y)))
                    || bar.is_some_and(|bar| contains(bar, (x, y)))
                {
                    continue;
                }
                let local_x = x.checked_sub(area.x)?;
                let local_y = y.checked_sub(area.y)?;
                if local_x >= surface.frame.width
                    || local_y >= surface.frame.height
                    || !contains(area, (x, y))
                {
                    return None;
                }
                let index =
                    usize::from(local_y) * usize::from(surface.frame.width) + usize::from(local_x);
                let source = surface.frame.cells.get(index)?;
                let before = previous
                    .decorations
                    .paint_cell(source, x, y, styles.as_ref());
                let after = next.paint_cell(source, x, y, styles.as_ref());
                if before != after {
                    push_cell(&mut patch_rows, x, y, after);
                }
            }
        }
        let mut new_mode_bar = None;
        if let (Some(previous_bar), Some(copy)) =
            (previous.mode_bar.as_ref(), self.copy_mode.as_ref())
        {
            let status = CopyStatus::new(copy);
            if status != previous_bar.status {
                let mut buffer = previous_bar.base.clone();
                let area = buffer.area;
                render::render_mode_bar(
                    &mut buffer,
                    area,
                    self.mode,
                    Some(copy),
                    None,
                    false,
                    &self.config.keybinds,
                    &self.config.palette,
                )?;
                let cells: Vec<_> = buffer
                    .content
                    .iter()
                    .map(CellData::from_ratatui_cell)
                    .collect();
                for (offset, (before, after)) in previous_bar.cells.iter().zip(&cells).enumerate() {
                    if before != after {
                        push_cell(
                            &mut patch_rows,
                            area.x + offset as u16,
                            area.y,
                            after.clone(),
                        );
                    }
                }
                new_mode_bar = Some((status, cells));
            }
        } else if self.mode == ClientShellMode::Copy {
            return None;
        }
        let cursor = self.retained_cursor(surface, area, bar);
        let previous = self.retained_composition.as_mut()?;
        if let (Some(bar), Some((status, cells))) = (previous.mode_bar.as_mut(), new_mode_bar) {
            bar.status = status;
            bar.cells = cells;
        }
        let old = &previous.decorations;
        let coverage_changed = next.link != old.link
            || next.selection != old.selection
            || next.selection_order != old.selection_order
            || !next.search_unchanged(old);
        if coverage_changed {
            self.last_occlusion = next.occlusion(self.hits.popup.as_ref(), bar);
        } else if next.cursor != old.cursor {
            let index = old.selection.iter().filter(|rect| !rect.is_empty()).count()
                + old.link.len()
                + old
                    .search
                    .as_ref()
                    .map_or(0, |search| search.draw[0].len() + search.draw[1].len());
            if old.cursor.is_empty()
                || next.cursor.is_empty()
                || !self
                    .last_occlusion
                    .move_cover(index, old.cursor, next.cursor)
            {
                self.last_occlusion = next.occlusion(self.hits.popup.as_ref(), bar);
            }
        }
        previous.decorations = next;
        self.last_composed_at = Some(std::time::Instant::now());
        self.selection_repaint_deadline = None;
        Some(surface_patch::ClientComposedSurfacePatch {
            rows: patch_rows,
            cursor,
        })
    }
}

pub(super) fn push_cell(rows: &mut Vec<PaneSurfacePatchRow>, x: u16, y: u16, cell: CellData) {
    if let Some(row) = rows
        .last_mut()
        .filter(|row| row.y == y && usize::from(row.x) + row.cells.len() == usize::from(x))
    {
        row.cells.push(cell);
    } else {
        rows.push(PaneSurfacePatchRow {
            x,
            y,
            cells: vec![cell],
        });
    }
}
