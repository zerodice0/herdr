//! Optional endpoint encoding that retains unchanged terminal cells across projections.

use super::{CellData, PaneSurfaceFrame, ServerMessage};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub(crate) const CAPABILITY: &str = "surface_reuse";
pub(crate) const MESSAGE_KIND: &str = "endpoint.surface-reuse.v1";

#[derive(Serialize, Deserialize)]
struct SurfaceReuse<S> {
    base_surface_revision: u64,
    surface: S,
}

pub(crate) fn message(
    base_surface_revision: u64,
    surface: &mut PaneSurfaceFrame,
) -> serde_json::Result<Option<ServerMessage>> {
    let cells = std::mem::take(&mut surface.frame.cells);
    let data = serde_json::to_string(&SurfaceReuse {
        base_surface_revision,
        surface: &*surface,
    });
    surface.frame.cells = cells;
    let message = ServerMessage::EndpointControl {
        kind: MESSAGE_KIND.into(),
        data: data?,
    };
    // JSON can expand non-cell data (for example escaped hyperlink URLs). A
    // failed compact encoding must fall back, not strand a newer snapshot.
    let size = bincode::serde::encode_into_std_write(
        &message,
        &mut std::io::sink(),
        bincode::config::standard(),
    );
    match size {
        Ok(size) => Ok((size <= super::MAX_FRAME_SIZE).then_some(message)),
        Err(error) => {
            tracing::warn!(%error, "failed to size surface reuse");
            Ok(None)
        }
    }
}

#[derive(Default)]
struct CellBaseline {
    boot_id: String,
    projection_revision: u64,
    surface_revision: u64,
    width: u16,
    height: u16,
    cells: Arc<Vec<CellData>>,
    // Patches can remove the maximum. In that case this upper bound only
    // postpones the shortcut until ordinary decoding can validate the grid.
    max_hyperlink: Option<u32>,
    popup: Option<PopupBaseline>,
}

impl CellBaseline {
    /// Whether a patch applies to exactly this baseline as its next revision.
    fn matches_patch(&self, patch: &super::PaneSurfacePatch) -> bool {
        patch.boot_id == self.boot_id
            && patch.projection_revision == self.projection_revision
            && patch.base_surface_revision == self.surface_revision
            && patch.surface_revision == self.surface_revision.saturating_add(1)
    }
}

#[cfg_attr(test, derive(Clone))]
pub(crate) struct RetainedGrid {
    pub(crate) base_projection_revision: u64,
    pub(crate) base_surface_revision: u64,
    cells: Arc<Vec<CellData>>,
}

impl RetainedGrid {
    pub(crate) fn expand(self, surface: &mut PaneSurfaceFrame) {
        surface.frame.cells = Arc::unwrap_or_clone(self.cells);
    }
}

impl CellBaseline {
    fn retain_grid(&mut self, surface: &PaneSurfaceFrame) -> RetainedGrid {
        let grid = RetainedGrid {
            base_projection_revision: self.projection_revision,
            base_surface_revision: self.surface_revision,
            cells: Arc::clone(&self.cells),
        };
        self.projection_revision = surface.projection_revision;
        self.surface_revision = surface.surface_revision;
        grid
    }

    fn can_retain_grid(&self, surface: &PaneSurfaceFrame) -> bool {
        surface.projection_revision > self.projection_revision
            && self.popup.is_none()
            && surface.popup.is_none()
            && surface.graphics.assets.is_empty()
            && surface.graphics.placements.is_empty()
            && surface.graphics.retained_assets.is_empty()
    }
}

pub(crate) struct DecodedMessage {
    pub(crate) message: ServerMessage,
    pub(crate) retained_grid: Option<RetainedGrid>,
}

impl From<ServerMessage> for DecodedMessage {
    fn from(message: ServerMessage) -> Self {
        Self {
            message,
            retained_grid: None,
        }
    }
}

struct PopupBaseline {
    terminal_id: String,
    width: u16,
    height: u16,
    cells: Vec<CellData>,
}

fn popup_baseline(surface: &PaneSurfaceFrame) -> Option<PopupBaseline> {
    surface.popup.as_ref().map(|popup| PopupBaseline {
        terminal_id: popup.terminal_id.clone(),
        width: popup.frame.width,
        height: popup.frame.height,
        cells: popup.frame.cells.clone(),
    })
}

/// Connection-local decoding happens before activation and presentation filtering, so
/// switching endpoints cannot discard a baseline needed by the next wire message.
#[derive(Default)]
pub(crate) struct Decoder {
    baseline: Option<CellBaseline>,
    surface_delta: bool,
    surface_scroll: bool,
}

impl Decoder {
    pub(crate) fn new(surface_delta: bool, surface_scroll: bool) -> Self {
        Self {
            baseline: None,
            surface_delta,
            surface_scroll,
        }
    }

    #[cfg(test)]
    pub(crate) fn decode(&mut self, message: ServerMessage) -> Result<ServerMessage, String> {
        let DecodedMessage {
            mut message,
            retained_grid,
        } = self.decode_message(message, false)?;
        if let (ServerMessage::PaneSurface(surface), Some(grid)) = (&mut message, retained_grid) {
            grid.expand(surface);
        }
        Ok(message)
    }

    pub(crate) fn decode_retaining_grid(
        &mut self,
        message: ServerMessage,
    ) -> Result<DecodedMessage, String> {
        self.decode_message(message, true)
    }

    fn decode_message(
        &mut self,
        message: ServerMessage,
        retain: bool,
    ) -> Result<DecodedMessage, String> {
        let message = match message {
            ServerMessage::EndpointControl { kind, data }
                if kind == super::surface_delta::MESSAGE_KIND =>
            {
                if !self.surface_delta {
                    return Err("surface delta was not negotiated".into());
                }
                return self.decode_delta(&data, retain);
            }
            ServerMessage::EndpointControl { kind, data }
                if kind == super::surface_scroll::MESSAGE_KIND =>
            {
                if !self.surface_scroll {
                    return Err("surface scroll was not negotiated".into());
                }
                return self
                    .decode_scroll(&data)
                    .map(|patch| ServerMessage::PaneSurfacePatch(patch).into());
            }
            ServerMessage::EndpointControl { kind, data } if kind == MESSAGE_KIND => {
                let reuse: SurfaceReuse<PaneSurfaceFrame> = serde_json::from_str(&data)
                    .map_err(|error| format!("invalid surface reuse: {error}"))?;
                let Some(base) = &mut self.baseline else {
                    return Err("surface reuse without a baseline".into());
                };
                let mut surface = reuse.surface;
                if base.boot_id != surface.boot_id
                    || base.surface_revision != reuse.base_surface_revision
                    || surface.surface_revision != base.surface_revision.saturating_add(1)
                    || base.width != surface.frame.width
                    || base.height != surface.frame.height
                    || !surface.frame.cells.is_empty()
                {
                    return Err("surface reuse does not match its baseline".into());
                }
                if retain && base.can_retain_grid(&surface) {
                    let grid = base.retain_grid(&surface);
                    return Ok(DecodedMessage {
                        message: ServerMessage::PaneSurface(surface),
                        retained_grid: Some(grid),
                    });
                }
                surface.frame.cells.clone_from(&base.cells);
                base.projection_revision = surface.projection_revision;
                base.surface_revision = surface.surface_revision;
                if self.surface_delta {
                    base.popup = popup_baseline(&surface);
                }
                return Ok(ServerMessage::PaneSurface(surface).into());
            }
            message => message,
        };
        match &message {
            ServerMessage::PaneSurface(surface) => {
                let base = self.baseline.get_or_insert_with(CellBaseline::default);
                base.boot_id.clone_from(&surface.boot_id);
                base.projection_revision = surface.projection_revision;
                base.surface_revision = surface.surface_revision;
                base.width = surface.frame.width;
                base.height = surface.frame.height;
                if let Some(cells) = Arc::get_mut(&mut base.cells) {
                    cells.clone_from(&surface.frame.cells);
                } else {
                    base.cells = Arc::new(surface.frame.cells.clone());
                }
                base.max_hyperlink = surface
                    .frame
                    .cells
                    .iter()
                    .filter_map(|cell| cell.hyperlink)
                    .max();
                if self.surface_delta {
                    base.popup = popup_baseline(surface);
                }
            }
            ServerMessage::PaneSurfacePatch(patch) => {
                if let Some(base) = &mut self.baseline {
                    if !base.matches_patch(patch) {
                        self.baseline = None;
                    } else {
                        for row in &patch.rows {
                            let start =
                                usize::from(row.y) * usize::from(base.width) + usize::from(row.x);
                            let end = start.saturating_add(row.cells.len());
                            if row.y >= base.height
                                || usize::from(row.x) + row.cells.len() > usize::from(base.width)
                                || end > base.cells.len()
                            {
                                return Err("surface patch exceeds the cell baseline".into());
                            }
                            Arc::make_mut(&mut base.cells)[start..end].clone_from_slice(&row.cells);
                            base.max_hyperlink = base
                                .max_hyperlink
                                .max(row.cells.iter().filter_map(|cell| cell.hyperlink).max());
                        }
                        base.surface_revision = patch.surface_revision;
                    }
                }
            }
            _ => {}
        }
        Ok(message.into())
    }

    fn decode_scroll(&mut self, data: &str) -> Result<super::PaneSurfacePatch, String> {
        let Some(base) = &mut self.baseline else {
            return Err("surface scroll without a baseline".into());
        };
        let scroll = super::surface_scroll::decode(data)?;
        if !base.matches_patch(&scroll.patch) {
            return Err("surface scroll does not match its baseline".into());
        }
        let patch = super::surface_scroll::apply(
            Arc::make_mut(&mut base.cells).as_mut_slice(),
            base.width,
            base.height,
            scroll,
        )?;
        base.max_hyperlink = base.max_hyperlink.max(
            patch
                .rows
                .iter()
                .flat_map(|row| &row.cells)
                .filter_map(|cell| cell.hyperlink)
                .max(),
        );
        base.surface_revision = patch.surface_revision;
        Ok(patch)
    }

    fn decode_delta(&mut self, data: &str, retain: bool) -> Result<DecodedMessage, String> {
        use super::surface_delta::{self, GridUpdate};
        let Some(base) = &mut self.baseline else {
            return Err("surface delta without a baseline".into());
        };
        let delta = surface_delta::decode_for(data, (base.width, base.height))?;
        let mut surface = delta.surface;
        if surface.boot_id != base.boot_id
            || delta.base_projection_revision != base.projection_revision
            || delta.base_surface_revision != base.surface_revision
            || surface.surface_revision != base.surface_revision.saturating_add(1)
            || surface.projection_revision < base.projection_revision
            || base.cells.len() != usize::from(base.width) * usize::from(base.height)
        {
            return Err("surface delta does not match its baseline".into());
        }
        if retain
            && delta.rows.is_empty()
            && delta.popup_cells.is_none()
            && base.can_retain_grid(&surface)
            && base
                .max_hyperlink
                .is_none_or(|index| (index as usize) < surface.frame.hyperlinks.len())
        {
            let grid = base.retain_grid(&surface);
            return Ok(DecodedMessage {
                message: ServerMessage::PaneSurface(surface),
                retained_grid: Some(grid),
            });
        }
        surface.frame.cells.clone_from(&base.cells);
        surface_delta::apply_rows(&mut surface.frame.cells, base.width, &delta.rows);
        match (&mut surface.popup, delta.popup_cells) {
            (None, None) => {}
            (Some(popup), Some(update)) => {
                let count = usize::from(popup.frame.width) * usize::from(popup.frame.height);
                match update {
                    GridUpdate::Replace(cells) => popup.frame.cells = cells,
                    GridUpdate::Patch(rows) => {
                        let previous = base
                            .popup
                            .as_ref()
                            .filter(|previous| {
                                previous.terminal_id == popup.terminal_id
                                    && previous.width == popup.frame.width
                                    && previous.height == popup.frame.height
                                    && previous.cells.len() == count
                            })
                            .ok_or("popup delta does not match its baseline")?;
                        popup.frame.cells.clone_from(&previous.cells);
                        surface_delta::apply_rows(&mut popup.frame.cells, previous.width, &rows);
                    }
                }
            }
            _ => return Err("popup delta is missing or unexpected".into()),
        }
        let max_hyperlink = |frame: &super::FrameData| -> Result<Option<u32>, String> {
            let max = frame.cells.iter().filter_map(|cell| cell.hyperlink).max();
            if max.is_some_and(|index| index as usize >= frame.hyperlinks.len()) {
                return Err("surface delta has an invalid hyperlink index".into());
            }
            Ok(max)
        };
        let max_main_hyperlink = max_hyperlink(&surface.frame)?;
        if let Some(popup) = surface.popup.as_ref() {
            max_hyperlink(&popup.frame)?;
        }
        // Validate the entire update before advancing either grid or revision.
        if !delta.rows.is_empty() {
            surface_delta::apply_rows(
                Arc::make_mut(&mut base.cells).as_mut_slice(),
                base.width,
                &delta.rows,
            );
        }
        base.max_hyperlink = max_main_hyperlink;
        base.popup = popup_baseline(&surface);
        base.projection_revision = surface.projection_revision;
        base.surface_revision = surface.surface_revision;
        Ok(ServerMessage::PaneSurface(surface).into())
    }
}
