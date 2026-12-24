//! Virtual rendering helpers for headless client frame streaming.

use std::sync::Arc;

use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
use ratatui::layout::{Position, Rect, Size};

#[cfg(test)]
use crate::app::state::AppState;
use crate::protocol::render_ansi::{BlitEncoder, EncodedBlit};
use crate::protocol::surface_scroll::{self, SurfaceScroll};
use crate::protocol::{
    CursorState, FrameData, PaneSurfaceFrame, PaneSurfacePatch, RenderEncoding, ServerMessage,
    SurfaceGraphicsAssetKey, SurfaceGraphicsScene, TerminalFrame,
};
#[cfg(test)]
use crate::terminal::TerminalRuntimeRegistry;

use super::client_shell::{RenderedSurfaceText, ShiftedPaneStamp, SurfaceCellCache};

/// Per-client render baseline for the negotiated render encoding.
pub(crate) enum ClientRenderState {
    /// Semantic clients compare full frame data and skip identical frames.
    Semantic {
        last_surface: Option<Arc<PaneSurfaceFrame>>,
        surface_cells: Option<Arc<SurfaceCellCache>>,
        surface_revision: u64,
        surface_reuse: bool,
        surface_delta: bool,
        surface_scroll: bool,
        recompute_pending: bool,
    },
    /// Terminal-ANSI clients keep a terminal diff encoder and sequence number.
    TerminalAnsi {
        blit_encoder: BlitEncoder,
        seq: u64,
        repaint_pending: bool,
    },
}

impl ClientRenderState {
    pub(crate) fn new(render_encoding: RenderEncoding) -> Self {
        match render_encoding {
            RenderEncoding::SemanticFrame => Self::Semantic {
                last_surface: None,
                surface_cells: None,
                surface_revision: 0,
                surface_reuse: false,
                surface_delta: false,
                surface_scroll: false,
                recompute_pending: false,
            },
            RenderEncoding::TerminalAnsi => Self::TerminalAnsi {
                blit_encoder: BlitEncoder::new(),
                seq: 0,
                repaint_pending: false,
            },
        }
    }

    pub(crate) fn enable_surface_reuse(&mut self, enabled: bool) {
        if let Self::Semantic { surface_reuse, .. } = self {
            *surface_reuse = enabled;
        }
    }

    pub(crate) fn enable_surface_delta(&mut self, enabled: bool) {
        if let Self::Semantic { surface_delta, .. } = self {
            *surface_delta = enabled;
        }
    }

    pub(crate) fn enable_surface_scroll(&mut self, enabled: bool) {
        if let Self::Semantic { surface_scroll, .. } = self {
            *surface_scroll = enabled;
        }
    }

    pub(crate) fn request_recompute(&mut self) {
        if let Self::Semantic {
            surface_delta: true,
            recompute_pending,
            ..
        } = self
        {
            *recompute_pending = true;
        } else {
            self.request_repaint();
        }
    }

    pub(crate) fn requires_recompute(&self) -> bool {
        matches!(
            self,
            Self::Semantic {
                recompute_pending: true,
                ..
            }
        )
    }

    pub(crate) fn reset_baseline(&mut self) {
        match self {
            Self::Semantic {
                last_surface,
                surface_cells,
                ..
            } => {
                *last_surface = None;
                *surface_cells = None;
            }
            Self::TerminalAnsi {
                blit_encoder,
                repaint_pending,
                ..
            } => {
                *blit_encoder = BlitEncoder::new();
                *repaint_pending = false;
            }
        }
    }

    pub(crate) fn request_repaint(&mut self) {
        match self {
            Self::Semantic {
                last_surface,
                surface_cells,
                ..
            } => {
                *last_surface = None;
                *surface_cells = None;
            }
            Self::TerminalAnsi {
                repaint_pending, ..
            } => *repaint_pending = true,
        }
    }

    pub(crate) fn prepare_frame(&mut self, frame: FrameData) -> Option<PreparedRender> {
        match self {
            Self::Semantic { .. } => None,
            Self::TerminalAnsi {
                blit_encoder,
                seq,
                repaint_pending,
            } => {
                if !*repaint_pending && blit_encoder.is_current(&frame) {
                    crate::render_prof::event("prepare_frame.ansi.skip_current");
                    return None;
                }
                let mut encoded = blit_encoder.encode(&frame, *repaint_pending);
                crate::render_prof::event("prepare_frame.ansi.changed");
                crate::render_prof::counter("prepare_frame.ansi.bytes", encoded.bytes.len() as u64);
                if encoded.full {
                    crate::render_prof::event("prepare_frame.ansi.full");
                } else {
                    crate::render_prof::event("prepare_frame.ansi.partial");
                }
                insert_graphics_before_sync_end(&mut encoded.bytes, &frame.graphics);
                crate::render_prof::counter(
                    "prepare_frame.graphics.bytes",
                    frame.graphics.len() as u64,
                );
                Some(PreparedRender::TerminalAnsi {
                    message: ServerMessage::Terminal(TerminalFrame {
                        seq: *seq + 1,
                        width: frame.width,
                        height: frame.height,
                        full: encoded.full,
                        bytes: encoded.bytes.clone(),
                    }),
                    frame,
                    encoded: Some(encoded),
                })
            }
        }
    }

    pub(crate) fn last_pane_surface(&self) -> Option<&PaneSurfaceFrame> {
        match self {
            Self::Semantic { last_surface, .. } => last_surface.as_deref(),
            Self::TerminalAnsi { .. } => None,
        }
    }

    pub(super) fn surface_cell_baseline(
        &self,
    ) -> Option<(&Arc<PaneSurfaceFrame>, &SurfaceCellCache)> {
        match self {
            Self::Semantic {
                last_surface,
                surface_cells,
                ..
            } => last_surface.as_ref().zip(surface_cells.as_deref()),
            Self::TerminalAnsi { .. } => None,
        }
    }

    pub(super) fn set_surface_cell_cache(&mut self, cache: Arc<SurfaceCellCache>) {
        if let Self::Semantic { surface_cells, .. } = self {
            *surface_cells = Some(cache);
        }
    }

    // The caller proves that the retained surface still describes the same
    // target, geometry, contents, and cursor. Only its projection changes.
    pub(super) fn prepare_metadata_projection(
        &self,
        boot_id: &str,
        projection_revision: u64,
    ) -> Option<PreparedRender> {
        let Self::Semantic {
            last_surface: Some(last),
            surface_revision,
            surface_delta,
            surface_reuse,
            recompute_pending: false,
            ..
        } = self
        else {
            return None;
        };
        if Arc::strong_count(last) != 1
            || last.boot_id != boot_id
            || last.projection_revision == projection_revision
            || last.popup.is_some()
            || !last.graphics.assets.is_empty()
            || !last.graphics.placements.is_empty()
            || !last.graphics.retained_assets.is_empty()
        {
            return None;
        }
        let mut surface = PaneSurfaceFrame {
            boot_id: boot_id.to_owned(),
            projection_revision,
            surface_revision: surface_revision.saturating_add(1),
            frame: grid_metadata(&last.frame, last.frame.cursor.clone()),
            panes: last.panes.clone(),
            splits: last.splits.clone(),
            popup: None,
            graphics: SurfaceGraphicsScene::default(),
        };
        let message = if *surface_delta {
            crate::protocol::surface_delta::message_reusing_grid(last, &mut surface, false)
                .map_err(|error| tracing::warn!(%error, "failed to encode metadata surface delta"))
                .ok()
                .flatten()
        } else {
            None
        }
        .or_else(|| {
            if !*surface_reuse {
                return None;
            }
            crate::protocol::surface_reuse::message(last.surface_revision, &mut surface)
                .map_err(|error| tracing::warn!(%error, "failed to encode metadata surface reuse"))
                .ok()
                .flatten()
        })?;
        Some(PreparedRender::SemanticGridReuse {
            message,
            surface: Box::new(surface),
            popup_cells_reused: false,
            preserve_cell_cache: true,
            queued_graphics_assets: Vec::new(),
        })
    }

    pub(super) fn prepare_rendered_pane_surface(
        &mut self,
        boot_id: &str,
        projection_revision: u64,
        text: &mut RenderedSurfaceText,
        mut graphics: SurfaceGraphicsScene,
        has_file_upload: bool,
        last_recipient: bool,
    ) -> Option<PreparedRender> {
        let Self::Semantic {
            last_surface,
            surface_cells,
            surface_revision,
            surface_delta,
            surface_reuse,
            recompute_pending,
            ..
        } = self
        else {
            return None;
        };
        if let Some(last) = last_surface
            .as_deref()
            .filter(|last| last.boot_id == boot_id)
        {
            let grid = text.frame_grid();
            let same_cells = text.tab_cells_match(last, surface_cells.as_deref());
            let same_frame = same_cells
                && last.frame.cursor == text.frame_header().cursor
                && last.frame.hyperlinks == grid.hyperlinks
                && last.frame.graphics == grid.graphics;
            let same_popup = match (
                last.popup.as_deref(),
                text.popup_header(),
                text.popup_grid(),
            ) {
                (None, None, None) => true,
                (Some(old), Some(next), Some(grid)) => {
                    (std::ptr::eq(&old.frame, grid) || old.frame == *grid)
                        && old.terminal_id == next.terminal_id
                        && old.title == next.title
                        && old.width == next.width
                        && old.height == next.height
                        && old.mouse_reporting == next.mouse_reporting
                        && old.sgr_pixel_mouse == next.sgr_pixel_mouse
                        && old.pixel_width == next.pixel_width
                        && old.pixel_height == next.pixel_height
                }
                _ => false,
            };
            if !has_file_upload
                && !*recompute_pending
                && last.projection_revision == projection_revision
                && graphics.assets.is_empty()
                && same_frame
                && same_popup
                && last.panes == text.panes
                && last.splits == text.splits
                && last.graphics.placements == graphics.placements
                && last.graphics.retained_assets == graphics.retained_assets
            {
                return None;
            }

            if same_cells
                && (*surface_delta
                    || (*surface_reuse
                        && same_frame
                        && text.popup_header().is_none()
                        && graphics.assets.is_empty()))
            {
                let popup_cells_reused = same_popup && text.popup_header().is_some();
                let popup = if popup_cells_reused {
                    text.popup_header()
                        .zip(text.popup_grid())
                        .map(|(popup, grid)| {
                            let mut popup = popup.clone();
                            popup.frame = grid_metadata(grid, grid.cursor.clone());
                            Box::new(popup)
                        })
                } else {
                    text.materialize_popup()
                };
                let mut surface = PaneSurfaceFrame {
                    boot_id: boot_id.to_owned(),
                    projection_revision,
                    surface_revision: surface_revision.saturating_add(1),
                    frame: grid_metadata(grid, text.frame_header().cursor.clone()),
                    panes: text.panes.clone(),
                    splits: text.splits.clone(),
                    popup,
                    graphics,
                };
                let mut message = (*surface_delta)
                    .then(|| crate::protocol::surface_delta::message_reusing_grid(last, &mut surface, popup_cells_reused))
                    .and_then(|result| result.map_err(|error| tracing::warn!(%error, "failed to encode retained grid delta")).ok().flatten());
                if message.is_none()
                    && *surface_reuse
                    && same_frame
                    && surface.popup.is_none()
                    && surface.graphics.assets.is_empty()
                {
                    message = crate::protocol::surface_reuse::message(
                        last.surface_revision,
                        &mut surface,
                    )
                    .map_err(|error| tracing::warn!(%error, "failed to encode surface reuse"))
                    .ok()
                    .flatten();
                }
                if let Some(message) = message {
                    let queued_graphics_assets = std::mem::take(&mut surface.graphics.assets)
                        .into_iter()
                        .map(|asset| asset.key)
                        .collect();
                    return Some(PreparedRender::SemanticGridReuse {
                        message,
                        surface: Box::new(surface),
                        popup_cells_reused,
                        preserve_cell_cache: false,
                        queued_graphics_assets,
                    });
                }
                graphics = surface.graphics;
            }
        }
        let (frame, panes, splits, popup) = if last_recipient {
            (
                text.take_frame(),
                std::mem::take(&mut text.panes),
                std::mem::take(&mut text.splits),
                text.take_popup(),
            )
        } else {
            (
                text.materialize_frame(),
                text.panes.clone(),
                text.splits.clone(),
                text.materialize_popup(),
            )
        };
        // Identical surfaces and metadata-only reuse have already been considered.
        self.prepare_changed_pane_surface(
            PaneSurfaceFrame {
                boot_id: boot_id.to_owned(),
                projection_revision,
                surface_revision: 0,
                frame,
                panes,
                splits,
                popup,
                graphics,
            },
            false,
        )
    }

    #[cfg(test)]
    pub(crate) fn prepare_pane_surface(
        &mut self,
        surface: PaneSurfaceFrame,
    ) -> Option<PreparedRender> {
        self.prepare_pane_surface_with_file(surface, false)
    }

    pub(crate) fn prepare_pane_surface_with_file(
        &mut self,
        surface: PaneSurfaceFrame,
        has_file_upload: bool,
    ) -> Option<PreparedRender> {
        let Self::Semantic {
            last_surface,
            recompute_pending,
            ..
        } = self
        else {
            return None;
        };
        if !has_file_upload
            && !*recompute_pending
            && surface.graphics.assets.is_empty()
            && last_surface.as_deref().is_some_and(|last| {
                last.projection_revision == surface.projection_revision
                    && last.frame == surface.frame
                    && last.panes == surface.panes
                    && last.splits == surface.splits
                    && last.popup == surface.popup
                    && last.graphics.placements == surface.graphics.placements
                    && last.graphics.retained_assets == surface.graphics.retained_assets
            })
        {
            return None;
        }
        self.prepare_changed_pane_surface(surface, true)
    }

    fn prepare_changed_pane_surface(
        &self,
        mut surface: PaneSurfaceFrame,
        try_surface_reuse: bool,
    ) -> Option<PreparedRender> {
        let Self::Semantic {
            last_surface,
            surface_revision,
            surface_delta,
            surface_reuse,
            ..
        } = self
        else {
            return None;
        };
        surface.surface_revision = surface_revision.saturating_add(1);
        let queued_graphics_assets = surface
            .graphics
            .assets
            .iter()
            .map(|asset| asset.key.clone())
            .collect();
        let mut message = ServerMessage::PaneSurface(surface);
        let delta = (*surface_delta)
            .then_some(last_surface.as_deref())
            .flatten()
            .and_then(|last| {
                crate::protocol::surface_delta::message(last, &mut message)
                    .map_err(|error| tracing::warn!(%error, "failed to encode surface delta"))
                    .ok()
                    .flatten()
            });
        let reused = if let ServerMessage::PaneSurface(surface) = &mut message {
            (delta.is_none() && try_surface_reuse && *surface_reuse)
                .then_some(last_surface.as_deref())
                .flatten()
                .filter(|last| {
                    last.boot_id == surface.boot_id
                        && last.frame == surface.frame
                        // Popup cells are not part of the reusable grid; keep their compact codec.
                        && surface.popup.is_none()
                        && surface.graphics.assets.is_empty()
                })
                .and_then(|last| {
                    crate::protocol::surface_reuse::message(last.surface_revision, surface)
                        .map_err(|error| tracing::warn!(%error, "failed to encode surface reuse"))
                        .ok()
                        .flatten()
                })
        } else {
            None
        };
        let (message, committed_surface) = if let Some(compact) = delta.or(reused) {
            let ServerMessage::PaneSurface(mut surface) = message else {
                unreachable!("prepared pane surface")
            };
            surface.graphics.assets = Vec::new();
            (compact, Some(Box::new(surface)))
        } else {
            // On a full update the message already owns the next baseline.
            (message, None)
        };
        Some(PreparedRender::Semantic {
            message,
            committed_surface,
            queued_graphics_assets,
        })
    }

    /// Prepares retained rows together with an image scene. Clients that support deltas get
    /// one built from the known rows; others need the complete surface.
    pub(crate) fn prepare_pane_surface_update(
        &mut self,
        mut patch: PaneSurfacePatch,
        mut graphics: SurfaceGraphicsScene,
        has_file_upload: bool,
    ) -> Option<PreparedRender> {
        if let Self::Semantic {
            last_surface: Some(last),
            surface_revision,
            surface_delta: true,
            recompute_pending: false,
            ..
        } = &*self
        {
            if last.boot_id != patch.boot_id
                || last.projection_revision != patch.projection_revision
                || last.surface_revision != patch.base_surface_revision
            {
                return None;
            }
            let mut panes = last.panes.clone();
            for pane in &mut panes {
                if let Some(updated) = patch.panes.iter().find(|new| new.pane_id == pane.pane_id) {
                    pane.clone_from(updated);
                }
            }
            if !has_file_upload
                && patch.rows.is_empty()
                && patch.cursor == last.frame.cursor
                && panes == last.panes
                && graphics == last.graphics
            {
                return None;
            }
            patch.surface_revision = surface_revision.saturating_add(1);
            // Rows are collected pane by pane; the delta codec requires screen order and
            // clients drop the connection otherwise.
            patch.rows.sort_unstable_by_key(|row| (row.y, row.x));
            let mut surface = PaneSurfaceFrame {
                boot_id: last.boot_id.clone(),
                projection_revision: last.projection_revision,
                surface_revision: patch.surface_revision,
                frame: FrameData {
                    cells: Vec::new(),
                    width: last.frame.width,
                    height: last.frame.height,
                    cursor: patch.cursor.clone(),
                    hyperlinks: last.frame.hyperlinks.clone(),
                    graphics: Vec::new(),
                },
                panes,
                splits: last.splits.clone(),
                popup: None,
                graphics,
            };
            match crate::protocol::surface_delta::message_from_rows(last, &surface, &patch.rows) {
                Ok(Some(message)) => {
                    let queued_graphics_assets = std::mem::take(&mut surface.graphics.assets)
                        .into_iter()
                        .map(|asset| asset.key)
                        .collect();
                    return Some(PreparedRender::SemanticUpdate {
                        message,
                        patch: Box::new(patch),
                        graphics: surface.graphics,
                        queued_graphics_assets,
                    });
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "failed to encode retained surface delta"),
            }
            graphics = surface.graphics;
        }
        let mut surface = self.last_pane_surface()?.clone();
        apply_pane_surface_patch(&mut surface, &patch);
        surface.graphics = graphics;
        self.prepare_pane_surface_with_file(surface, has_file_upload)
    }

    pub(super) fn prepare_pane_surface_patch(
        &self,
        mut patch: PaneSurfacePatch,
        scrolls: Vec<SurfaceScroll>,
        shifted: Vec<ShiftedPaneStamp>,
    ) -> Option<PreparedRender> {
        let Self::Semantic {
            last_surface,
            surface_revision,
            surface_scroll,
            ..
        } = self
        else {
            return None;
        };
        if self.requires_recompute() {
            return None;
        }
        let last = last_surface.as_deref()?;
        if last.boot_id != patch.boot_id
            || last.projection_revision != patch.projection_revision
            || last.surface_revision != patch.base_surface_revision
        {
            return None;
        }
        patch.surface_revision = surface_revision.saturating_add(1);
        if !scrolls.is_empty() {
            if !surface_scroll::known_scrolls_fit(&last.frame, &scrolls) {
                return None;
            }
            if *surface_scroll {
                let inner = ServerMessage::PaneSurfacePatch(patch);
                if let Some(message) = surface_scroll::known_message(&scrolls, &inner) {
                    let ServerMessage::PaneSurfacePatch(patch) = inner else {
                        unreachable!("known scroll carries a pane patch");
                    };
                    return Some(PreparedRender::SemanticPatch {
                        message,
                        encoded: Some(Box::new(patch)),
                        scrolls,
                        shifted,
                    });
                }
                let ServerMessage::PaneSurfacePatch(inner) = inner else {
                    unreachable!("known scroll carries a pane patch");
                };
                patch = inner;
            }
            surface_scroll::expand_known(&last.frame, &scrolls, &mut patch);
            return Some(PreparedRender::SemanticPatch {
                message: ServerMessage::PaneSurfacePatch(patch),
                encoded: None,
                scrolls: Vec::new(),
                shifted,
            });
        }

        let scrolled = (*surface_scroll)
            .then(|| surface_scroll::message(last, &patch))
            .flatten();
        Some(match scrolled {
            Some(message) => PreparedRender::SemanticPatch {
                message,
                encoded: Some(Box::new(patch)),
                scrolls,
                shifted,
            },
            None => PreparedRender::SemanticPatch {
                message: ServerMessage::PaneSurfacePatch(patch),
                encoded: None,
                scrolls,
                shifted,
            },
        })
    }

    pub(crate) fn commit_sent_frame(&mut self, prepared: PreparedRender) {
        match (self, prepared) {
            (
                Self::Semantic {
                    last_surface,
                    surface_cells,
                    surface_revision,
                    recompute_pending,
                    ..
                },
                PreparedRender::Semantic {
                    message,
                    committed_surface,
                    ..
                },
            ) => {
                let surface = if let Some(surface) = committed_surface {
                    Arc::from(surface)
                } else {
                    let ServerMessage::PaneSurface(mut surface) = message else {
                        unreachable!("full semantic message owns its baseline");
                    };
                    surface.graphics.assets = Vec::new();
                    Arc::new(surface)
                };
                *surface_revision = surface.surface_revision;
                *last_surface = Some(surface);
                *surface_cells = None;
                *recompute_pending = false;
            }
            (
                Self::Semantic {
                    last_surface,
                    surface_cells,
                    surface_revision,
                    recompute_pending,
                    ..
                },
                PreparedRender::SemanticGridReuse {
                    mut surface,
                    popup_cells_reused,
                    preserve_cell_cache,
                    ..
                },
            ) => {
                let last = Arc::make_mut(last_surface.as_mut().expect("prepared retained grid"));
                surface.frame.cells = std::mem::take(&mut last.frame.cells);
                if popup_cells_reused {
                    let old = last.popup.as_mut().expect("retained popup grid");
                    let new = surface.popup.as_mut().expect("prepared popup grid");
                    new.frame.cells = std::mem::take(&mut old.frame.cells);
                }
                *surface_revision = surface.surface_revision;
                *last = *surface;
                if !preserve_cell_cache {
                    *surface_cells = None;
                }
                *recompute_pending = false;
            }
            (
                Self::Semantic {
                    last_surface,
                    surface_cells,
                    surface_revision,
                    ..
                },
                PreparedRender::SemanticPatch {
                    message,
                    encoded,
                    scrolls,
                    shifted,
                },
            ) => {
                let patch = match (encoded, message) {
                    (Some(patch), _) => *patch,
                    (None, ServerMessage::PaneSurfacePatch(patch)) => patch,
                    (None, _) => unreachable!("a plain semantic patch carries its pane patch"),
                };
                let surface =
                    Arc::make_mut(last_surface.as_mut().expect("prepared patch baseline"));
                for scroll in &scrolls {
                    surface_scroll::apply_scroll(
                        &mut surface.frame.cells,
                        surface.frame.width,
                        scroll,
                    );
                }
                apply_pane_surface_patch(surface, &patch);
                if let Some(cache) = surface_cells {
                    Arc::make_mut(cache).invalidate_patch(&patch, &shifted, surface.frame.width);
                }
                *surface_revision = patch.surface_revision;
            }
            (
                Self::Semantic {
                    last_surface,
                    surface_cells,
                    surface_revision,
                    ..
                },
                PreparedRender::SemanticUpdate {
                    patch, graphics, ..
                },
            ) => {
                let surface =
                    Arc::make_mut(last_surface.as_mut().expect("prepared update baseline"));
                apply_pane_surface_patch(surface, &patch);
                if let Some(cache) = surface_cells {
                    Arc::make_mut(cache).invalidate_patch(&patch, &[], surface.frame.width);
                }
                surface.graphics = graphics;
                *surface_revision = patch.surface_revision;
            }
            (
                Self::TerminalAnsi {
                    blit_encoder,
                    seq,
                    repaint_pending,
                },
                PreparedRender::TerminalAnsi {
                    frame,
                    encoded: Some(encoded),
                    ..
                },
            ) => {
                blit_encoder.commit(frame, encoded);
                *seq += 1;
                *repaint_pending = false;
            }
            _ => {}
        }
    }
}

fn grid_metadata(grid: &FrameData, cursor: Option<CursorState>) -> FrameData {
    FrameData {
        cells: Vec::new(),
        width: grid.width,
        height: grid.height,
        cursor,
        hyperlinks: grid.hyperlinks.clone(),
        graphics: grid.graphics.clone(),
    }
}

// Planning validates all rows and pane IDs before any send. The server does not yield
// between planning and commit, so applying the accepted patch cannot fail partway through.
fn apply_pane_surface_patch(surface: &mut PaneSurfaceFrame, patch: &PaneSurfacePatch) {
    debug_assert_eq!(surface.boot_id, patch.boot_id);
    debug_assert_eq!(surface.projection_revision, patch.projection_revision);
    debug_assert_eq!(surface.surface_revision, patch.base_surface_revision);
    for row in &patch.rows {
        let start = usize::from(row.y) * usize::from(surface.frame.width) + usize::from(row.x);
        surface.frame.cells[start..start + row.cells.len()].clone_from_slice(&row.cells);
    }
    for updated in &patch.panes {
        let pane = surface
            .panes
            .iter_mut()
            .find(|pane| pane.pane_id == updated.pane_id)
            .expect("planned patch pane");
        pane.clone_from(updated);
    }
    surface.frame.cursor.clone_from(&patch.cursor);
    surface.surface_revision = patch.surface_revision;
}

fn insert_graphics_before_sync_end(encoded: &mut Vec<u8>, graphics: &[u8]) {
    if graphics.is_empty() {
        return;
    }

    if let Some(sync_end) = crate::protocol::render_ansi::final_sync_output_end(encoded) {
        encoded.splice(sync_end..sync_end, graphics.iter().copied());
    } else {
        encoded.extend_from_slice(graphics);
    }
}

/// A prepared client render message plus any baseline state needed after send.
pub(crate) enum PreparedRender {
    Semantic {
        message: ServerMessage,
        committed_surface: Option<Box<PaneSurfaceFrame>>,
        queued_graphics_assets: Vec<SurfaceGraphicsAssetKey>,
    },
    SemanticGridReuse {
        message: ServerMessage,
        surface: Box<PaneSurfaceFrame>,
        popup_cells_reused: bool,
        preserve_cell_cache: bool,
        queued_graphics_assets: Vec<SurfaceGraphicsAssetKey>,
    },
    SemanticPatch {
        message: ServerMessage,
        /// The pane patch a compact `message` encodes; `None` when `message` is that patch.
        encoded: Option<Box<PaneSurfacePatch>>,
        scrolls: Vec<SurfaceScroll>,
        shifted: Vec<ShiftedPaneStamp>,
    },
    /// Retained rows plus an image scene, encoded as one delta.
    SemanticUpdate {
        message: ServerMessage,
        patch: Box<PaneSurfacePatch>,
        /// The scene without pixel payloads.
        graphics: SurfaceGraphicsScene,
        queued_graphics_assets: Vec<SurfaceGraphicsAssetKey>,
    },
    TerminalAnsi {
        message: ServerMessage,
        frame: FrameData,
        encoded: Option<EncodedBlit>,
    },
}

impl PreparedRender {
    pub(crate) fn message(&self) -> &ServerMessage {
        match self {
            Self::Semantic { message, .. }
            | Self::SemanticGridReuse { message, .. }
            | Self::SemanticPatch { message, .. }
            | Self::SemanticUpdate { message, .. }
            | Self::TerminalAnsi { message, .. } => message,
        }
    }

    /// Graphics metadata represented by this semantic update plus only the
    /// asset keys whose pixel payloads were queued. This is independent of the
    /// selected wire codec and avoids cloning asset byte vectors.
    pub(crate) fn queued_surface_graphics(
        &self,
    ) -> Option<(&SurfaceGraphicsScene, &[SurfaceGraphicsAssetKey])> {
        match self {
            Self::Semantic {
                message,
                committed_surface,
                queued_graphics_assets,
            } => {
                let surface = match (committed_surface.as_deref(), message) {
                    (Some(surface), _) => surface,
                    (None, ServerMessage::PaneSurface(surface)) => surface,
                    (None, _) => return None,
                };
                Some((&surface.graphics, queued_graphics_assets))
            }
            Self::SemanticGridReuse {
                surface,
                queued_graphics_assets,
                ..
            } => Some((&surface.graphics, queued_graphics_assets)),
            Self::SemanticUpdate {
                graphics,
                queued_graphics_assets,
                ..
            } => Some((graphics, queued_graphics_assets)),
            Self::SemanticPatch { .. } | Self::TerminalAnsi { .. } => None,
        }
    }

    pub(crate) fn has_queued_surface_assets(&self) -> bool {
        matches!(self, Self::Semantic { queued_graphics_assets, .. } | Self::SemanticGridReuse { queued_graphics_assets, .. } if !queued_graphics_assets.is_empty())
    }

    /// Removes the largest inline payload from a full semantic surface while
    /// preserving placement metadata. Largest-first guarantees that a fitting
    /// smaller asset is not discarded behind an oversized one. Equal sizes use
    /// deterministic scene order. Encoded delta/reuse messages return `None`; callers
    /// can invalidate that baseline and retry as a full surface.
    pub(crate) fn pop_pane_surface_asset(&mut self) -> Option<SurfaceGraphicsAssetKey> {
        let Self::Semantic {
            message: ServerMessage::PaneSurface(surface),
            queued_graphics_assets,
            ..
        } = self
        else {
            return None;
        };
        let index = surface
            .graphics
            .assets
            .iter()
            .enumerate()
            .max_by_key(|(index, asset)| (asset.data.len(), *index))?
            .0;
        let asset = surface.graphics.assets.remove(index);
        let key = asset.key;
        if let Some(index) = queued_graphics_assets
            .iter()
            .position(|queued| *queued == key)
        {
            queued_graphics_assets.remove(index);
        }
        Some(key)
    }
}

struct CursorTrackingBackend {
    inner: TestBackend,
    rendered_cursor: Option<Position>,
}

impl CursorTrackingBackend {
    fn new(width: u16, height: u16) -> Self {
        Self {
            inner: TestBackend::new(width, height),
            rendered_cursor: None,
        }
    }

    fn buffer(&self) -> &ratatui::buffer::Buffer {
        self.inner.buffer()
    }

    fn rendered_cursor(&self) -> Option<CursorState> {
        self.rendered_cursor.map(|pos| CursorState {
            x: pos.x,
            y: pos.y,
            visible: true,
            shape: 0,
        })
    }
}

impl Backend for CursorTrackingBackend {
    type Error = std::convert::Infallible;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        self.inner.draw(content)
    }

    fn append_lines(&mut self, n: u16) -> Result<(), Self::Error> {
        self.inner.append_lines(n)
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.hide_cursor()?;
        self.rendered_cursor = None;
        Ok(())
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Self::Error> {
        let position = position.into();
        self.inner.set_cursor_position(position)?;
        self.rendered_cursor = Some(position);
        Ok(())
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        self.inner.size()
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush()
    }
}

#[cfg(test)]
pub(crate) type RenderedTabSurface = (
    ratatui::buffer::Buffer,
    Option<CursorState>,
    Vec<((u16, u16), String, String)>,
    crate::ui::TabSurfaceLayout,
);

/// Renders only the active tab's pane surface at an origin-relative client viewport.
#[cfg(test)]
pub(crate) fn render_tab_surface_virtual(
    app_state: &AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
    layout: crate::ui::TabSurfaceLayout,
    area: Rect,
) -> RenderedTabSurface {
    let surface = crate::ui::TabSurfaceView {
        target: layout.target,
        pane_infos: &layout.pane_infos,
        split_borders: &layout.split_borders,
    };
    let cursor = crate::ui::tab_surface_cursor(app_state, terminal_runtimes, surface);
    let hyperlinks = crate::ui::tab_surface_hyperlinks(app_state, terminal_runtimes, surface);

    let mut buffer = draw_to_buffer(area, |frame| {
        crate::ui::render_tab_surface(app_state, terminal_runtimes, surface, frame, |_| false);
    });
    drop_unpresented_cells(&mut buffer);

    (buffer, cursor, hyperlinks, layout)
}

/// Draws into a fresh virtual buffer without diffing it into a second screen.
pub(super) fn draw_to_buffer(
    area: Rect,
    render: impl FnOnce(&mut ratatui::Frame),
) -> ratatui::buffer::Buffer {
    let mut terminal = ratatui::Terminal::with_options(
        TestBackend::new(0, 0),
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(area),
        },
    )
    .expect("a fixed viewport should never fail");
    render(&mut terminal.get_frame());
    std::mem::take(terminal.current_buffer_mut())
}

/// Blanks the cells `Buffer::diff` never presents: skipped cells and the one behind a wide
/// grapheme, unless an emoji presentation selector makes ratatui draw that cell explicitly.
pub(super) fn drop_unpresented_cells(buffer: &mut ratatui::buffer::Buffer) {
    let mut covered = false;
    let mut presents_covered = false;
    for cell in &mut buffer.content {
        let symbol = cell.symbol();
        let wide = is_wide_symbol(symbol);
        let presented = !cell.skip && !covered;
        let next_presents_covered = presented && wide && symbol.contains('\u{fe0f}');
        if cell.skip || (covered && !presents_covered) {
            cell.reset();
        }
        covered = wide;
        presents_covered = next_presents_covered;
    }
}

pub(super) fn is_wide_symbol(symbol: &str) -> bool {
    use unicode_width::UnicodeWidthStr;

    symbol.len() > 1 && symbol.width() > 1
}

/// Renders one server-owned terminal directly for `terminal attach` clients.
pub(crate) fn render_terminal_virtual(
    runtime: &crate::terminal::TerminalRuntime,
    area: Rect,
) -> (ratatui::buffer::Buffer, Option<CursorState>) {
    let suppress_cursor = runtime.synchronized_output_active();
    let backend = CursorTrackingBackend::new(area.width, area.height);
    let mut terminal = ratatui::Terminal::new(backend).expect("TestBackend::new should never fail");

    terminal
        .draw(|frame| {
            runtime.render(frame, area, true);
        })
        .expect("render to TestBackend should never fail");

    let buffer = terminal.backend().buffer().clone();
    let cursor = (!suppress_cursor)
        .then(|| runtime.cursor_state(area, true))
        .flatten()
        .map(|cursor| CursorState {
            x: cursor.x,
            y: cursor.y,
            visible: cursor.visible && !crate::ui::pane_is_scrolled_back(runtime),
            shape: cursor.shape,
        })
        .or_else(|| {
            (!suppress_cursor)
                .then(|| terminal.backend().rendered_cursor())
                .flatten()
        });

    (buffer, cursor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ClientShellPopupSurface, PaneSurfacePatchRow};

    fn popup_surface(content: &str) -> PaneSurfaceFrame {
        let pane = ratatui::buffer::Buffer::with_lines(["pane"]);
        let popup = ratatui::buffer::Buffer::with_lines([content]);
        PaneSurfaceFrame {
            boot_id: "boot-1".into(),
            projection_revision: 1,
            surface_revision: 1,
            frame: FrameData::from_ratatui_buffer_with_hyperlinks(&pane, None, &[]),
            panes: Vec::new(),
            splits: Vec::new(),
            popup: Some(Box::new(ClientShellPopupSurface {
                terminal_id: "popup-terminal".into(),
                title: "popup".into(),
                width: None,
                height: None,
                frame: FrameData::from_ratatui_buffer_with_hyperlinks(&popup, None, &[]),
                mouse_reporting: false,
                sgr_pixel_mouse: false,
                pixel_width: 0,
                pixel_height: 0,
            })),
            graphics: crate::protocol::SurfaceGraphicsScene::default(),
        }
    }

    #[test]
    fn surface_delta_recompute_preserves_wire_baseline_but_epoch_reset_drops_it() {
        for enabled in [false, true] {
            let mut state = ClientRenderState::new(RenderEncoding::SemanticFrame);
            state.enable_surface_delta(enabled);
            let mut surface = popup_surface("popup");
            surface.popup = None;
            surface.frame = FrameData::from_ratatui_buffer(
                &ratatui::buffer::Buffer::empty(Rect::new(0, 0, 120, 40)),
                None,
            );
            let initial = state.prepare_pane_surface(surface.clone()).unwrap();
            state.commit_sent_frame(initial);
            state.request_recompute();
            assert_eq!(state.last_pane_surface().is_some(), enabled);
            assert_eq!(state.requires_recompute(), enabled);
            // A freshness request still emits a new revision when every cell is equal.
            let fresh = state.prepare_pane_surface(surface.clone()).unwrap();
            assert_eq!(
                matches!(fresh.message(), ServerMessage::EndpointControl { kind, .. }
                if kind == crate::protocol::surface_delta::MESSAGE_KIND),
                enabled
            );
            assert_eq!(
                state.requires_recompute(),
                enabled,
                "prepare must not commit"
            );
            state.commit_sent_frame(fresh);
            assert!(!state.requires_recompute());
            assert_eq!(state.last_pane_surface().unwrap().surface_revision, 2);
            state.request_repaint();
            assert!(state.last_pane_surface().is_none());
            let recovery = state.prepare_pane_surface(surface).unwrap();
            assert!(
                matches!(recovery.message(), ServerMessage::PaneSurface(frame) if frame.surface_revision == 3)
            );
        }
    }

    #[test]
    fn surface_reuse_preserves_projection_and_patch_baselines_without_resending_cells() {
        for enabled in [false, true] {
            let mut state = ClientRenderState::new(RenderEncoding::SemanticFrame);
            state.enable_surface_reuse(enabled);
            let mut decoder = crate::protocol::surface_reuse::Decoder::default();
            let mut surface = popup_surface("popup");
            surface.popup = None;
            let buffer = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 240, 100));
            surface.frame = FrameData::from_ratatui_buffer(&buffer, None);
            let initial = state.prepare_pane_surface(surface.clone()).unwrap();
            decoder.decode(initial.message().clone()).unwrap();
            state.commit_sent_frame(initial);

            surface.projection_revision += 1;
            let update = state.prepare_pane_surface(surface.clone()).unwrap();
            let mut bytes = Vec::new();
            crate::protocol::write_message(&mut bytes, update.message()).unwrap();
            if enabled {
                assert!(
                    matches!(update.message(), ServerMessage::EndpointControl { kind, .. }
                    if kind == crate::protocol::surface_reuse::MESSAGE_KIND)
                );
                assert!(
                    bytes.len() < 2000,
                    "metadata update was {} bytes",
                    bytes.len()
                );
            } else {
                assert!(matches!(update.message(), ServerMessage::PaneSurface(_)));
                assert!(bytes.len() > 100_000);
            }
            let ServerMessage::PaneSurface(decoded) =
                decoder.decode(update.message().clone()).unwrap()
            else {
                panic!("decoded full surface");
            };
            assert_eq!(decoded.frame, surface.frame);
            assert_eq!(decoded.projection_revision, surface.projection_revision);
            assert_eq!(decoded.surface_revision, 2);
            state.commit_sent_frame(update);

            let mut changed_cell = surface.frame.cells[0].clone();
            changed_cell.symbol = "x".into();
            let patch = state
                .prepare_pane_surface_patch(
                    PaneSurfacePatch {
                        boot_id: surface.boot_id.clone(),
                        projection_revision: surface.projection_revision,
                        base_surface_revision: 2,
                        surface_revision: 0,
                        rows: vec![crate::protocol::PaneSurfacePatchRow {
                            x: 0,
                            y: 0,
                            cells: vec![changed_cell.clone()],
                        }],
                        panes: Vec::new(),
                        cursor: None,
                    },
                    Vec::new(),
                    Vec::new(),
                )
                .unwrap();
            decoder.decode(patch.message().clone()).unwrap();
            state.commit_sent_frame(patch);
            surface.frame.cells[0] = changed_cell;
            surface.projection_revision += 1;
            let update = state.prepare_pane_surface(surface.clone()).unwrap();
            let ServerMessage::PaneSurface(decoded) =
                decoder.decode(update.message().clone()).unwrap()
            else {
                panic!("decoded surface after patch");
            };
            assert_eq!(decoded.frame, surface.frame);
            assert_eq!(decoded.surface_revision, 4);
            state.commit_sent_frame(update);

            // A changed border or terminal cell must still reach the client.
            surface.frame.cells[0].symbol = "y".into();
            let changed = state.prepare_pane_surface(surface.clone()).unwrap();
            assert!(matches!(changed.message(), ServerMessage::PaneSurface(_)));
            let ServerMessage::PaneSurface(decoded) =
                decoder.decode(changed.message().clone()).unwrap()
            else {
                panic!("changed full surface");
            };
            assert_eq!(decoded.frame, surface.frame);
            state.commit_sent_frame(changed);

            state.request_repaint();
            assert!(matches!(
                state.prepare_pane_surface(surface).unwrap().message(),
                ServerMessage::PaneSurface(_)
            ));
        }
    }

    #[test]
    fn surface_reuse_keeps_popup_cells_on_the_binary_codec() {
        let mut state = ClientRenderState::new(RenderEncoding::SemanticFrame);
        state.enable_surface_reuse(true);
        let mut surface = popup_surface("popup");
        let buffer = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 400, 100));
        surface.popup.as_mut().unwrap().frame = FrameData::from_ratatui_buffer(&buffer, None);
        let initial = state.prepare_pane_surface(surface.clone()).unwrap();
        state.commit_sent_frame(initial);
        surface.projection_revision += 1;
        let update = state.prepare_pane_surface(surface).unwrap();
        assert!(matches!(update.message(), ServerMessage::PaneSurface(_)));
        let mut bytes = Vec::new();
        crate::protocol::write_message(&mut bytes, update.message()).unwrap();
        assert!(bytes.len() < crate::protocol::MAX_FRAME_SIZE);
    }

    #[test]
    fn surface_reuse_falls_back_when_json_metadata_exceeds_the_frame_limit() {
        let mut state = ClientRenderState::new(RenderEncoding::SemanticFrame);
        state.enable_surface_reuse(true);
        let mut surface = popup_surface("popup");
        surface.popup = None;
        surface.frame.hyperlinks = vec!["\"".repeat(crate::protocol::MAX_FRAME_SIZE / 2)];
        let initial = state.prepare_pane_surface(surface.clone()).unwrap();
        state.commit_sent_frame(initial);
        surface.projection_revision += 1;
        let update = state.prepare_pane_surface(surface).unwrap();
        assert!(matches!(update.message(), ServerMessage::PaneSurface(_)));
        let mut bytes = Vec::new();
        crate::protocol::write_message(&mut bytes, update.message()).unwrap();
        assert!(bytes.len() < crate::protocol::MAX_FRAME_SIZE);
    }

    #[test]
    fn deferred_file_upload_keeps_identical_metadata_and_retries_without_committing() {
        for reuse in [false, true] {
            let mut state = ClientRenderState::new(RenderEncoding::SemanticFrame);
            state.enable_surface_reuse(reuse);
            let surface = popup_surface("native");
            let first = state.prepare_pane_surface(surface.clone()).unwrap();
            state.commit_sent_frame(first);
            assert!(state.prepare_pane_surface(surface.clone()).is_none());
            let file = state
                .prepare_pane_surface_with_file(surface.clone(), true)
                .unwrap();
            let retry = state
                .prepare_pane_surface_with_file(surface.clone(), true)
                .unwrap();
            let config = bincode::config::standard();
            assert_eq!(
                bincode::serde::encode_to_vec(file.message(), config).unwrap(),
                bincode::serde::encode_to_vec(retry.message(), config).unwrap()
            );
            state.commit_sent_frame(retry);
            assert!(state.prepare_pane_surface(surface).is_none());
        }
    }

    #[test]
    fn retained_image_update_orders_rows_collected_from_several_panes() {
        let mut state = ClientRenderState::new(RenderEncoding::SemanticFrame);
        state.enable_surface_delta(true);
        let mut surface = popup_surface("base");
        surface.popup = None;
        let buffer = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 80, 24));
        surface.frame = FrameData::from_ratatui_buffer(&buffer, None);
        let initial = state.prepare_pane_surface(surface.clone()).unwrap();
        state.commit_sent_frame(initial);
        let base = state.last_pane_surface().unwrap().clone();

        let mut cell = base.frame.cells[0].clone();
        cell.symbol = "x".into();
        // The right pane first, then the left pane on the same and on an earlier row.
        let rows = [(40, 1), (40, 2), (0, 0), (0, 2)].map(|(x, y)| PaneSurfacePatchRow {
            x,
            y,
            cells: vec![cell.clone(); 2],
        });
        let patch = PaneSurfacePatch {
            boot_id: base.boot_id.clone(),
            projection_revision: base.projection_revision,
            base_surface_revision: base.surface_revision,
            surface_revision: 0,
            rows: rows.to_vec(),
            panes: Vec::new(),
            cursor: base.frame.cursor.clone(),
        };
        let update = state
            .prepare_pane_surface_update(patch, base.graphics.clone(), false)
            .unwrap();
        let ServerMessage::EndpointControl { data, .. } = update.message() else {
            panic!("expected a delta");
        };
        let decoded = crate::protocol::surface_delta::decode(data).unwrap();
        let mut cells = base.frame.cells.clone();
        crate::protocol::surface_delta::apply_rows(&mut cells, 80, &decoded.rows);
        state.commit_sent_frame(update);
        assert_eq!(cells, state.last_pane_surface().unwrap().frame.cells);
        assert_eq!(cells.iter().filter(|cell| cell.symbol == "x").count(), 8);
    }

    #[test]
    fn popup_only_surface_changes_are_not_deduplicated() {
        let mut state = ClientRenderState::new(RenderEncoding::SemanticFrame);
        let prepared = state
            .prepare_pane_surface(popup_surface("first"))
            .expect("initial surface");
        state.commit_sent_frame(prepared);

        assert!(state
            .prepare_pane_surface(popup_surface("second"))
            .is_some());
    }

    #[test]
    fn forced_full_surface_keeps_the_connection_revision_monotonic() {
        let mut state = ClientRenderState::new(RenderEncoding::SemanticFrame);
        let prepared = state
            .prepare_pane_surface(popup_surface("first"))
            .expect("initial surface");
        state.commit_sent_frame(prepared);
        state.request_repaint();

        let prepared = state
            .prepare_pane_surface(popup_surface("replacement"))
            .expect("forced replacement surface");
        assert!(matches!(
            prepared.message(),
            ServerMessage::PaneSurface(surface) if surface.surface_revision == 2
        ));
        state.commit_sent_frame(prepared);
        assert_eq!(state.last_pane_surface().unwrap().surface_revision, 2);
    }

    #[test]
    fn direct_buffer_matches_a_presented_screen() {
        let symbols = [
            "a",
            " ",
            "",
            "한",
            "┼",
            "❤\u{fe0f}",
            "👩‍👩‍👧‍👦",
            "ｶ\u{ff9e}",
            "e\u{301}",
        ];
        let area = Rect::new(0, 0, 7, 5);
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        for _ in 0..3000 {
            let cells = (0..35)
                .map(|_| {
                    let mut cell = ratatui::buffer::Cell::default();
                    cell.set_symbol(symbols[next(symbols.len())]);
                    if next(3) == 0 {
                        cell.set_bg(ratatui::style::Color::Red);
                    }
                    cell.skip = next(12) == 0;
                    cell
                })
                .collect::<Vec<_>>();
            let fill = |frame: &mut ratatui::Frame| {
                frame.buffer_mut().content.clone_from_slice(&cells);
            };
            let mut terminal = ratatui::Terminal::new(TestBackend::new(7, 5)).unwrap();
            terminal.draw(fill).unwrap();
            let mut direct = draw_to_buffer(area, fill);
            drop_unpresented_cells(&mut direct);
            assert_eq!(&direct, terminal.backend().buffer());
        }
    }
}
