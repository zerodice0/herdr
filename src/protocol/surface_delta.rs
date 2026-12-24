//! Optional sparse delivery of a completely recomputed pane surface.

use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};

use super::{CellData, PaneSurfaceFrame, PaneSurfacePatchRow, ServerMessage};

mod decode;

pub(crate) const CAPABILITY: &str = "surface_delta";
pub(crate) const MESSAGE_KIND: &str = "endpoint.surface-delta.v1";
pub(crate) const MAX_SPANS: usize = 4096;

// This binary layout is frozen with MESSAGE_KIND, independently of the v1 core.
#[derive(Serialize, Deserialize)]
pub(crate) struct SurfaceDelta<S, R = Vec<PaneSurfacePatchRow>, P = GridUpdate> {
    pub(crate) base_projection_revision: u64,
    pub(crate) base_surface_revision: u64,
    pub(crate) surface: S,
    pub(crate) rows: R,
    pub(crate) popup_cells: Option<P>,
}

#[derive(Serialize, Deserialize)]
pub(crate) enum GridUpdate {
    Patch(Vec<PaneSurfacePatchRow>),
    Replace(Vec<CellData>),
}

#[cfg(test)]
pub(crate) fn decode(data: &str) -> Result<SurfaceDelta<PaneSurfaceFrame>, String> {
    decode::decode(data, None)
}

pub(crate) fn decode_for(
    data: &str,
    expected: (u16, u16),
) -> Result<SurfaceDelta<PaneSurfaceFrame>, String> {
    decode::decode(data, Some(expected))
}

pub(crate) fn apply_rows(cells: &mut [CellData], width: u16, rows: &[PaneSurfacePatchRow]) {
    for row in rows {
        let start = usize::from(row.y) * usize::from(width) + usize::from(row.x);
        cells[start..start + row.cells.len()].clone_from_slice(&row.cells);
    }
}

#[derive(Serialize)]
struct CellSpan<'a> {
    x: u16,
    y: u16,
    cells: &'a [CellData],
}

#[derive(Serialize)]
enum GridUpdateRef<'a> {
    Patch(Vec<CellSpan<'a>>),
    Replace(&'a [CellData]),
}

fn changed_rows<'a>(
    last: &[CellData],
    next: &'a [CellData],
    width: u16,
    full_size: usize,
) -> Result<Option<Vec<CellSpan<'a>>>, String> {
    let mut rows = Vec::new();
    if width == 0 {
        return Ok(Some(rows));
    }
    let mut size = 0;
    for (y, (old_row, new_row)) in last
        .chunks(usize::from(width))
        .zip(next.chunks(usize::from(width)))
        .enumerate()
    {
        let mut changed = old_row
            .iter()
            .zip(new_row)
            .enumerate()
            .filter_map(|(x, (old, new))| (old != new).then_some(x))
            .peekable();
        while let Some(start) = changed.next() {
            let mut end = start + 1;
            while changed.next_if_eq(&end).is_some() {
                end += 1;
            }
            let span = CellSpan {
                x: start as u16,
                y: y as u16,
                cells: &new_row[start..end],
            };
            size += encoded_size(&span)?;
            // This lower bound excludes metadata, so aborting cannot discard a smaller delta.
            if rows.len() == MAX_SPANS
                || base64::encoded_len(size, false).is_none_or(|size| size >= full_size)
            {
                return Ok(None);
            }
            rows.push(span);
        }
    }
    Ok(Some(rows))
}

fn encoded_size(value: &impl Serialize) -> Result<usize, String> {
    let mut writer = bincode::enc::write::SizeWriter::default();
    bincode::serde::encode_into_writer(value, &mut writer, bincode::config::standard())
        .map_err(|error| error.to_string())?;
    Ok(writer.bytes_written)
}

fn has_graphics(surface: &PaneSurfaceFrame) -> bool {
    !surface.graphics.assets.is_empty()
        || !surface.graphics.placements.is_empty()
        || !surface.graphics.retained_assets.is_empty()
}

fn frame_limit(surface: &PaneSurfaceFrame) -> usize {
    if has_graphics(surface) {
        super::MAX_GRAPHICS_FRAME_SIZE
    } else {
        super::MAX_FRAME_SIZE
    }
}

/// A cell always encodes a symbol length, two colors, modifier, skip, and link
/// option. A wide character's trailing cell can have an empty symbol.
const MIN_CELL_BYTES: usize = 6;

/// Encodes an update whose changed rows are already known, so neither grid is copied or
/// compared. `surface` carries everything except its cells. Returns `None` when a complete
/// surface could be smaller.
pub(crate) fn message_from_rows(
    last: &PaneSurfaceFrame,
    surface: &PaneSurfaceFrame,
    rows: &[PaneSurfacePatchRow],
) -> Result<Option<ServerMessage>, String> {
    if last.boot_id != surface.boot_id
        || last.frame.width != surface.frame.width
        || last.frame.height != surface.frame.height
        || surface.popup.is_some()
        || !surface.frame.cells.is_empty()
        || rows.len() > MAX_SPANS
        || !decode::metadata_without_cells_fits(surface)
    {
        return Ok(None);
    }
    let asset_bytes: usize = surface
        .graphics
        .assets
        .iter()
        .map(|asset| asset.data.len())
        .sum();
    let limit = frame_limit(surface)
        .min(asset_bytes.saturating_add(last.frame.cells.len() * MIN_CELL_BYTES));
    let delta = SurfaceDelta {
        base_projection_revision: last.projection_revision,
        base_surface_revision: last.surface_revision,
        surface,
        rows,
        popup_cells: None::<GridUpdate>,
    };
    if base64::encoded_len(encoded_size(&delta)?, false).is_none_or(|size| size > limit) {
        return Ok(None);
    }
    let bytes = bincode::serde::encode_to_vec(&delta, bincode::config::standard())
        .map_err(|error| error.to_string())?;
    let message = ServerMessage::EndpointControl {
        kind: MESSAGE_KIND.into(),
        data: STANDARD_NO_PAD.encode(bytes),
    };
    Ok((encoded_size(&message)? <= limit).then_some(message))
}

/// The caller has proved the main grid equal. Keep the same delta representation,
/// but size it against a lower bound instead of serializing/comparing that grid.
pub(crate) fn message_reusing_grid(
    last: &PaneSurfaceFrame,
    surface: &mut PaneSurfaceFrame,
    reuse_popup_cells: bool,
) -> Result<Option<ServerMessage>, String> {
    let count = |frame: &super::FrameData| usize::from(frame.width) * usize::from(frame.height);
    if last.boot_id != surface.boot_id
        || (last.frame.width, last.frame.height) != (surface.frame.width, surface.frame.height)
        || last.frame.cells.len() != count(&surface.frame)
        || !surface.frame.cells.is_empty()
        || !decode::metadata_without_cells_fits(surface)
    {
        return Ok(None);
    }
    let popup_count = surface
        .popup
        .as_ref()
        .map_or(0, |popup| count(&popup.frame));
    let previous_popup = surface.popup.as_ref().and_then(|next| {
        last.popup.as_ref().filter(|old| {
            old.terminal_id == next.terminal_id
                && old.frame.width == next.frame.width
                && old.frame.height == next.frame.height
                && old.frame.cells.len() == popup_count
        })
    });
    if (reuse_popup_cells
        && (previous_popup.is_none()
            || surface
                .popup
                .as_ref()
                .is_some_and(|popup| !popup.frame.cells.is_empty())))
        || (!reuse_popup_cells
            && surface
                .popup
                .as_ref()
                .is_some_and(|popup| popup.frame.cells.len() != popup_count))
    {
        return Ok(None);
    }
    let assets: usize = surface
        .graphics
        .assets
        .iter()
        .map(|asset| asset.data.len())
        .sum();
    let limit = frame_limit(surface).min(
        assets
            .saturating_add((last.frame.cells.len() + popup_count) * MIN_CELL_BYTES)
            .saturating_sub(1),
    );
    let popup_grid = surface
        .popup
        .as_mut()
        .map(|popup| std::mem::take(&mut popup.frame.cells));
    let result = (|| {
        let popup_cells = match (&popup_grid, previous_popup) {
            (Some(_), Some(_)) if reuse_popup_cells => Some(GridUpdateRef::Patch(Vec::new())),
            (Some(grid), Some(old)) => {
                let Some(rows) = changed_rows(&old.frame.cells, grid, old.frame.width, limit)?
                else {
                    return Ok(None);
                };
                Some(GridUpdateRef::Patch(rows))
            }
            (Some(grid), None) => Some(GridUpdateRef::Replace(grid)),
            (None, _) => None,
        };
        let delta = SurfaceDelta {
            base_projection_revision: last.projection_revision,
            base_surface_revision: last.surface_revision,
            surface: &*surface,
            rows: &[] as &[PaneSurfacePatchRow],
            popup_cells,
        };
        if base64::encoded_len(encoded_size(&delta)?, false).is_none_or(|size| size > limit) {
            return Ok(None);
        }
        let bytes = bincode::serde::encode_to_vec(&delta, bincode::config::standard())
            .map_err(|error| error.to_string())?;
        let message = ServerMessage::EndpointControl {
            kind: MESSAGE_KIND.into(),
            data: STANDARD_NO_PAD.encode(bytes),
        };
        Ok((encoded_size(&message)? <= limit).then_some(message))
    })();
    if let (Some(popup), Some(grid)) = (surface.popup.as_mut(), popup_grid) {
        popup.frame.cells = grid;
    }
    result
}

pub(crate) fn message(
    last: &PaneSurfaceFrame,
    full: &mut ServerMessage,
) -> Result<Option<ServerMessage>, String> {
    let ServerMessage::PaneSurface(surface) = &*full else {
        return Ok(None);
    };
    let expected_cells = usize::from(surface.frame.width) * usize::from(surface.frame.height);
    if last.boot_id != surface.boot_id
        || last.frame.width != surface.frame.width
        || last.frame.height != surface.frame.height
        || last.frame.cells.len() != expected_cells
        || !decode::metadata_fits(surface)
    {
        return Ok(None);
    }
    // If the delta is smaller than even the cheapest possible whole grid, we
    // need not walk every cell again just to size a message we won't send.
    let min_full_size = (expected_cells
        + surface
            .popup
            .as_ref()
            .map_or(0, |popup| popup.frame.cells.len()))
        * MIN_CELL_BYTES;
    let ServerMessage::PaneSurface(surface) = full else {
        return Ok(None);
    };
    let max = frame_limit(surface);
    let cells = std::mem::take(&mut surface.frame.cells);
    let popup_grid = surface
        .popup
        .as_mut()
        .map(|popup| std::mem::take(&mut popup.frame.cells));
    let mut full_body_size = None;
    let encoded = (|| {
        let Some(rows) = changed_rows(&last.frame.cells, &cells, surface.frame.width, max)? else {
            return Ok(None);
        };
        let popup_cells = if let (Some(popup), Some(grid)) = (&surface.popup, &popup_grid) {
            if let Some(previous) = last.popup.as_ref().filter(|previous| {
                previous.terminal_id == popup.terminal_id
                    && previous.frame.width == popup.frame.width
                    && previous.frame.height == popup.frame.height
                    && previous.frame.cells.len() == grid.len()
            }) {
                let Some(rows) = changed_rows(&previous.frame.cells, grid, popup.frame.width, max)?
                else {
                    return Ok(None);
                };
                Some(GridUpdateRef::Patch(rows))
            } else {
                Some(GridUpdateRef::Replace(grid))
            }
        } else {
            None
        };
        let delta = SurfaceDelta {
            base_projection_revision: last.projection_revision,
            base_surface_revision: last.surface_revision,
            surface: &*surface,
            rows,
            popup_cells,
        };
        let size = encoded_size(&delta)?;
        let encoded_len = base64::encoded_len(size, false).ok_or("surface delta size overflow")?;
        if encoded_len > max {
            return Ok(None);
        }
        if encoded_len >= min_full_size {
            // A stripped frame already includes each empty grid's one-byte
            // length field. The full message adds a varint enum tag of at most
            // five bytes to this body. Reject clearly larger deltas before
            // allocating their binary and base64 buffers.
            let mut body_size = encoded_size(surface)? + encoded_size(&cells)? - 1;
            if let Some(grid) = &popup_grid {
                body_size += encoded_size(grid)? - 1;
            }
            if encoded_len >= body_size + 5 {
                return Ok(None);
            }
            full_body_size = Some(body_size);
        }
        bincode::serde::encode_to_vec(&delta, bincode::config::standard())
            .map(Some)
            .map_err(|error| error.to_string())
    })();
    surface.frame.cells = cells;
    if let (Some(popup), Some(cells)) = (surface.popup.as_mut(), popup_grid) {
        popup.frame.cells = cells;
    }
    let Some(bytes) = encoded? else {
        return Ok(None);
    };
    let message = ServerMessage::EndpointControl {
        kind: MESSAGE_KIND.into(),
        data: STANDARD_NO_PAD.encode(bytes),
    };
    let size = encoded_size(&message)?;
    if size > max {
        return Ok(None);
    }
    let fits = size < min_full_size
        || full_body_size.is_some_and(|body| size <= body)
        || (full_body_size.is_none_or(|body| size < body + 5) && size < encoded_size(full)?);
    Ok(fits.then_some(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ClientShellPopupSurface, FrameData};
    use ratatui::{buffer::Buffer, layout::Rect};

    fn surface() -> PaneSurfaceFrame {
        PaneSurfaceFrame {
            boot_id: "boot".into(),
            projection_revision: 1,
            surface_revision: 1,
            frame: FrameData::from_ratatui_buffer(&Buffer::empty(Rect::new(0, 0, 120, 40)), None),
            panes: Vec::new(),
            splits: Vec::new(),
            popup: None,
            graphics: Default::default(),
        }
    }

    fn framed_len(message: &ServerMessage) -> usize {
        let mut bytes = Vec::new();
        crate::protocol::write_message(&mut bytes, message).unwrap();
        bytes.len()
    }

    fn reconstruct(last: &PaneSurfaceFrame, next: &PaneSurfaceFrame) -> ServerMessage {
        let mut decoder = crate::protocol::surface_reuse::Decoder::new(true, false);
        decoder
            .decode(ServerMessage::PaneSurface(last.clone()))
            .unwrap();
        let update = message(last, &mut ServerMessage::PaneSurface(next.clone()))
            .unwrap()
            .expect("smaller delta");
        let mut bytes = Vec::new();
        crate::protocol::write_message(&mut bytes, &update).unwrap();
        let wire = crate::protocol::read_message(
            &mut bytes.as_slice(),
            crate::protocol::MAX_GRAPHICS_FRAME_SIZE,
        )
        .unwrap();
        let ServerMessage::PaneSurface(decoded) = decoder.decode(wire).unwrap() else {
            panic!("full surface");
        };
        assert_eq!(&decoded, next);
        update
    }

    #[test]
    fn surface_delta_keeps_a_cell_plus_projection_update_small() {
        let last = surface();
        let mut next = last.clone();
        next.surface_revision += 1;
        next.projection_revision += 1;
        next.frame.cells[0].symbol = "x".into();
        reconstruct(&last, &next);
        let expected = next.clone();
        let mut full = ServerMessage::PaneSurface(next);
        let update = message(&last, &mut full).unwrap().expect("sparse delta");
        assert!(framed_len(&update) < 1000);
        let ServerMessage::PaneSurface(next) = full else {
            panic!("full fallback");
        };
        assert_eq!(next, expected, "encoding must not consume the target grid");
    }

    #[test]
    fn unchanged_main_grid_encodes_the_same_delta_with_a_popup_change() {
        let mut last = surface();
        last.popup = Some(Box::new(ClientShellPopupSurface {
            terminal_id: "popup".into(),
            title: "popup".into(),
            width: None,
            height: None,
            frame: FrameData::from_ratatui_buffer(&Buffer::with_lines(["wide 界", "prompt"]), None),
            mouse_reporting: false,
            sgr_pixel_mouse: false,
            pixel_width: 0,
            pixel_height: 0,
        }));
        let mut next = last.clone();
        next.surface_revision += 1;
        next.projection_revision += 1;
        for reuse_popup in [true, false] {
            if !reuse_popup {
                next.popup.as_mut().unwrap().frame.cells[0].symbol = "P".into();
            }
            let regular = reconstruct(&last, &next);
            let mut header = next.clone();
            header.frame.cells.clear();
            if reuse_popup {
                header.popup.as_mut().unwrap().frame.cells.clear();
            }
            let fast = message_reusing_grid(&last, &mut header, reuse_popup)
                .unwrap()
                .expect("known equal grid chooses compact delta");
            let encode = |message: &ServerMessage| {
                let mut bytes = Vec::new();
                crate::protocol::write_message(&mut bytes, message).unwrap();
                bytes
            };
            assert_eq!(encode(&fast), encode(&regular));
        }
    }

    #[test]
    fn surface_delta_keeps_popup_typing_small() {
        let mut last = surface();
        last.popup = Some(Box::new(ClientShellPopupSurface {
            terminal_id: "popup".into(),
            title: "popup".into(),
            width: None,
            height: None,
            frame: FrameData::from_ratatui_buffer(&Buffer::empty(Rect::new(0, 0, 100, 30)), None),
            mouse_reporting: false,
            sgr_pixel_mouse: false,
            pixel_width: 0,
            pixel_height: 0,
        }));
        let mut next = last.clone();
        next.surface_revision += 1;
        next.popup.as_mut().unwrap().frame.cells[0].symbol = "x".into();
        let update = reconstruct(&last, &next);
        assert!(framed_len(&update) < 1000);
        let mut replaced = next.clone();
        replaced.surface_revision += 1;
        replaced.popup.as_mut().unwrap().terminal_id = "replacement".into();
        reconstruct(&next, &replaced);
        let mut closed = replaced.clone();
        closed.surface_revision += 1;
        closed.popup = None;
        reconstruct(&replaced, &closed);
        let mut opened = closed.clone();
        opened.surface_revision += 1;
        opened.popup = last.popup;
        reconstruct(&closed, &opened);
    }

    #[test]
    fn surface_delta_reconstructs_cursor_hyperlinks_and_new_assets() {
        use crate::protocol::{
            CursorState, SurfaceGraphicsAsset, SurfaceGraphicsAssetKey, SurfaceGraphicsFormat,
            SurfaceGraphicsSource,
        };
        let last = surface();
        let mut next = last.clone();
        next.surface_revision += 1;
        next.projection_revision += 1;
        next.frame.cursor = Some(CursorState {
            x: 3,
            y: 2,
            visible: true,
            shape: 1,
        });
        next.frame.hyperlinks = vec!["https://example.com/\"quoted\"".into()];
        next.frame.cells[0].hyperlink = Some(0);
        next.graphics.assets.push(SurfaceGraphicsAsset {
            key: SurfaceGraphicsAssetKey {
                source: SurfaceGraphicsSource::PaneLayer {
                    pane_id: "w1:p1".into(),
                    layer_id: "image".into(),
                },
                image_width: 1,
                image_height: 1,
                format: SurfaceGraphicsFormat::Rgba,
                data_len: 4,
                data_fingerprint: 1,
            },
            data: vec![0, 128, 255, 255],
        });
        assert!(framed_len(&reconstruct(&last, &next)) < 1000);
        let mut changed = next.clone();
        changed.surface_revision += 1;
        changed.graphics.assets[0].data[0] = 255;
        changed.graphics.assets[0].key.data_fingerprint = 2;
        changed.frame.hyperlinks[0] = "https://other.example".into();
        reconstruct(&next, &changed);
    }

    #[test]
    fn surface_delta_uses_full_for_resize_and_when_full_is_smaller() {
        let last = surface();
        let mut next = last.clone();
        next.surface_revision += 1;
        for cell in &mut next.frame.cells {
            cell.symbol = "x".into();
        }
        assert!(
            message(&last, &mut ServerMessage::PaneSurface(next.clone()))
                .unwrap()
                .is_none()
        );
        next.frame.width += 1;
        assert!(message(&last, &mut ServerMessage::PaneSurface(next))
            .unwrap()
            .is_none());
    }

    #[test]
    fn surface_delta_rejects_wrong_baselines_and_invalid_metadata_without_advancing() {
        let last = surface();
        let mut next = last.clone();
        next.surface_revision += 1;
        next.frame.cells[0].symbol = "x".into();
        let update = reconstruct(&last, &next);
        let ServerMessage::EndpointControl { data, .. } = &update else {
            panic!("delta");
        };
        for case in 0..9 {
            let mut corrupt = decode(data).unwrap();
            match case {
                0 => corrupt.base_surface_revision += 1,
                1 => corrupt.base_projection_revision += 1,
                2 => corrupt.surface.surface_revision += 1,
                3 => corrupt.surface.boot_id = "different boot".into(),
                4 => corrupt.surface.frame.width += 1,
                5 => corrupt
                    .surface
                    .frame
                    .cells
                    .push(next.frame.cells[0].clone()),
                6 => corrupt.rows[0].cells[0].hyperlink = Some(0),
                7 => corrupt.rows.push(corrupt.rows[0].clone()),
                8 => corrupt.surface.projection_revision = 0,
                _ => unreachable!(),
            }
            let mut decoder = crate::protocol::surface_reuse::Decoder::new(true, false);
            decoder
                .decode(ServerMessage::PaneSurface(last.clone()))
                .unwrap();
            let bad = ServerMessage::EndpointControl {
                kind: MESSAGE_KIND.into(),
                data: STANDARD_NO_PAD.encode(
                    bincode::serde::encode_to_vec(&corrupt, bincode::config::standard()).unwrap(),
                ),
            };
            assert!(decoder.decode(bad).is_err(), "case {case}");
            let ServerMessage::PaneSurface(decoded) = decoder.decode(update.clone()).unwrap()
            else {
                panic!("full reconstruction");
            };
            assert_eq!(decoded, next);
        }
    }

    #[test]
    fn surface_delta_shares_baselines_with_legacy_patches_and_reuse() {
        let last = surface();
        let mut next = last.clone();
        next.surface_revision += 1;
        next.frame.cells[0].symbol = "a".into();
        let mut decoder = crate::protocol::surface_reuse::Decoder::new(true, false);
        decoder.decode(ServerMessage::PaneSurface(last)).unwrap();
        decoder
            .decode(ServerMessage::PaneSurfacePatch(
                crate::protocol::PaneSurfacePatch {
                    boot_id: next.boot_id.clone(),
                    projection_revision: next.projection_revision,
                    base_surface_revision: 1,
                    surface_revision: 2,
                    rows: vec![PaneSurfacePatchRow {
                        x: 0,
                        y: 0,
                        cells: vec![next.frame.cells[0].clone()],
                    }],
                    panes: Vec::new(),
                    cursor: None,
                },
            ))
            .unwrap();
        let base_revision = next.surface_revision;
        next.surface_revision += 1;
        next.projection_revision += 1;
        let reused = crate::protocol::surface_reuse::message(base_revision, &mut next)
            .unwrap()
            .unwrap();
        decoder.decode(reused).unwrap();
        let mut latest = next.clone();
        latest.surface_revision += 1;
        latest.projection_revision += 1;
        latest.frame.cells[1].symbol = "b".into();
        let update = message(&next, &mut ServerMessage::PaneSurface(latest.clone()))
            .unwrap()
            .unwrap();
        let ServerMessage::PaneSurface(decoded) = decoder.decode(update).unwrap() else {
            panic!("full reconstruction");
        };
        assert_eq!(decoded, latest);
    }

    #[test]
    fn surface_delta_checkerboard_borrows_cells_and_bounds_run_planning() {
        let last = surface();
        let mut next = last.clone();
        for (index, cell) in next.frame.cells.iter_mut().enumerate() {
            if index % 2 == 0 {
                cell.symbol = "x".into();
            }
        }
        let spans = changed_rows(&last.frame.cells, &next.frame.cells, 120, usize::MAX)
            .unwrap()
            .unwrap();
        assert_eq!(spans.len(), next.frame.cells.len() / 2);
        for span in spans {
            let start = usize::from(span.y) * 120 + usize::from(span.x);
            assert_eq!(span.cells.as_ptr(), next.frame.cells[start..].as_ptr());
        }
        assert!(changed_rows(&last.frame.cells, &next.frame.cells, 120, 1)
            .unwrap()
            .is_none());
        let mut large =
            FrameData::from_ratatui_buffer(&Buffer::empty(Rect::new(0, 0, 120, 100)), None);
        let baseline = large.cells.clone();
        for (index, cell) in large.cells.iter_mut().enumerate() {
            if index % 2 == 0 {
                cell.symbol = "x".into();
            }
        }
        assert!(changed_rows(&baseline, &large.cells, 120, usize::MAX)
            .unwrap()
            .is_none());
    }

    #[test]
    fn surface_delta_v1_binary_fixture_is_frozen() {
        use sha2::{Digest, Sha256};
        let last = surface();
        let mut next = last.clone();
        next.surface_revision += 1;
        next.projection_revision += 1;
        next.frame.cells[0].symbol = "x".into();
        let update = reconstruct(&last, &next);
        let mut bytes = Vec::new();
        crate::protocol::write_message(&mut bytes, &update).unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(bytes)),
            "1effe2cbf998ff334bda9151995b87d54e646a1b90c10d853723d5bc1c8a84bf"
        );
    }

    #[test]
    fn surface_delta_rejects_invalid_spans_atomically_and_requires_negotiation() {
        let last = surface();
        let mut next = last.clone();
        next.surface_revision += 1;
        next.frame.cells[0].symbol = "x".into();
        let update = message(&last, &mut ServerMessage::PaneSurface(next.clone()))
            .unwrap()
            .unwrap();
        let mut legacy = crate::protocol::surface_reuse::Decoder::default();
        legacy
            .decode(ServerMessage::PaneSurface(last.clone()))
            .unwrap();
        assert!(legacy.decode(update.clone()).is_err());
        let mut decoder = crate::protocol::surface_reuse::Decoder::new(true, false);
        decoder.decode(ServerMessage::PaneSurface(last)).unwrap();
        let ServerMessage::EndpointControl { data, .. } = &update else {
            panic!("delta");
        };
        let mut corrupt = decode(data).unwrap();
        corrupt.rows.push(PaneSurfacePatchRow {
            x: 0,
            y: 40,
            cells: vec![next.frame.cells[0].clone()],
        });
        let bad = ServerMessage::EndpointControl {
            kind: MESSAGE_KIND.into(),
            data: STANDARD_NO_PAD.encode(
                bincode::serde::encode_to_vec(&corrupt, bincode::config::standard()).unwrap(),
            ),
        };
        assert!(decoder.decode(bad).is_err());
        let ServerMessage::PaneSurface(decoded) = decoder.decode(update.clone()).unwrap() else {
            panic!("recovered");
        };
        assert_eq!(decoded, next);
        assert!(
            decoder.decode(update.clone()).is_err(),
            "duplicate revision"
        );
        assert!(decode("not-base64!").is_err());
        let mut trailing = STANDARD_NO_PAD.decode(data).unwrap();
        trailing.push(0);
        assert!(decode(&STANDARD_NO_PAD.encode(trailing)).is_err());
    }
}
