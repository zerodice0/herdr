use super::*;
use crate::protocol::{
    SurfaceGraphicsAsset, SurfaceGraphicsAssetKey, SurfaceGraphicsFormat, SurfaceGraphicsPlacement,
    SurfaceGraphicsSource, SurfaceGraphicsTarget,
};

fn image(
    target: SurfaceGraphicsTarget,
    x: u16,
    y: u16,
    id: u32,
) -> (SurfaceGraphicsAsset, SurfaceGraphicsPlacement) {
    let key = SurfaceGraphicsAssetKey {
        source: SurfaceGraphicsSource::Terminal {
            target,
            image_id: id,
        },
        image_width: 1,
        image_height: 1,
        format: SurfaceGraphicsFormat::Rgba,
        data_len: 4,
        data_fingerprint: u64::from(id),
    };
    (
        SurfaceGraphicsAsset {
            key: key.clone(),
            data: vec![1, 2, 3, 4],
        },
        SurfaceGraphicsPlacement {
            asset: key,
            logical_placement_id: id,
            x,
            y,
            cols: 1,
            rows: 1,
            source_x: 0,
            source_y: 0,
            source_width: 1,
            source_height: 1,
            x_offset: 0,
            y_offset: 0,
            z: 0,
            scrollback_offset: 0,
        },
    )
}

fn add_main_image(
    surface: &mut PaneSurfaceFrame,
    layout: ClientShellLayout,
    point: (u16, u16),
    id: u32,
) {
    let (asset, placement) = image(
        SurfaceGraphicsTarget::Pane {
            pane_id: "pane_1".into(),
        },
        point.0 - layout.pane_surface.x,
        point.1 - layout.pane_surface.y,
        id,
    );
    surface.graphics.assets.push(asset);
    surface.graphics.placements.push(placement);
}

#[cfg(unix)]
#[test]
fn failed_direct_ack_composition_restores_graphics_for_inline_retry() {
    use crate::kitty_graphics::surface::host_image_id;

    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    let mut pane = surface();
    let (mut asset, mut placement) = image(
        SurfaceGraphicsTarget::Pane {
            pane_id: "pane_1".into(),
        },
        0,
        0,
        71,
    );
    asset.key.source = SurfaceGraphicsSource::PaneLayer {
        pane_id: "pane_1".into(),
        layer_id: "direct-rollback".into(),
    };
    placement.asset = asset.key.clone();
    let key = asset.key.clone();
    pane.graphics.assets.push(asset);
    pane.graphics.placements.push(placement);
    state.set_pane_surface(pane);

    // Model an ACK arriving while projection pairing makes composition unavailable.
    state.pending_pane_surface = Some(surface());
    let image_id = host_image_id(state.graphics_scope(), &key);
    let graphics_before = format!("{:?}", state.graphics);
    let checkpoint = state.direct_graphics_checkpoint();
    assert!(state.trust_direct_graphics_asset(&key, image_id));
    assert!(state.compose(106, 20).is_none());
    state.restore_direct_graphics_checkpoint(checkpoint);
    assert_eq!(format!("{:?}", state.graphics), graphics_before);

    // Once pairing is available, fallback still owns the asset and uploads it normally.
    state.pending_pane_surface = None;
    let retry = state.compose(106, 20).expect("fallback frame");
    assert!(String::from_utf8_lossy(&retry.graphics.into_inline_bytes()).contains("a=t"));
}

fn is_placed(bytes: &[u8], point: (u16, u16)) -> bool {
    String::from_utf8_lossy(bytes).contains(&format!("\x1b[{};{}H", point.1 + 1, point.0 + 1))
}

fn assert_graphics_cover(state: &mut ClientShellState, covered: Rect, cols: u16, rows: u16) {
    let layout = state.layout(cols, rows);
    let covered = covered.intersection(layout.pane_surface);
    assert!(!covered.is_empty());
    let inside = (covered.right() - 1, covered.bottom() - 1);
    let outside = (layout.pane_surface.y..layout.pane_surface.bottom())
        .find_map(|y| {
            (layout.pane_surface.x..layout.pane_surface.right())
                .find(|&x| !covered.contains((x, y).into()))
                .map(|x| (x, y))
        })
        .unwrap();
    let mut surface = surface();
    add_main_image(&mut surface, layout, outside, 1);
    add_main_image(&mut surface, layout, inside, 2);
    state.set_pane_surface(surface);
    let frame = state.compose(cols, rows).unwrap();
    assert!(
        is_placed(&frame.graphics.clone().into_inline_bytes(), outside),
        "outside={outside:?} cover={covered:?}"
    );
    assert!(
        !is_placed(&frame.graphics.clone().into_inline_bytes(), inside),
        "inside={inside:?} cover={covered:?}"
    );
}

#[test]
fn shrinking_settings_patch_unmasks_images_and_restores_dimmed_links() {
    use crate::api::schema::{IntegrationInfo, IntegrationState, IntegrationTarget};

    const SIZE: (u16, u16) = (106, 40);
    const LINK: &str = "https://example.test/hidden";
    let make_state = || {
        let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
        state.set_snapshot(Box::new(snapshot()));
        state.open_settings_overlay();
        if let Some(ClientShellOverlay::Settings(settings)) = state.overlay.as_mut() {
            settings.section = ClientSettingsSection::Integrations;
            settings.integrations = IntegrationTarget::ALL
                .into_iter()
                .map(|target| IntegrationInfo {
                    target,
                    label: "integration".into(),
                    command: "integration".into(),
                    available: true,
                    state: IntegrationState::Current,
                })
                .collect();
        }
        let layout = state.layout(SIZE.0, SIZE.1);
        let mut surface = surface();
        let mut buffer = Buffer::empty(Rect::new(
            0,
            0,
            layout.pane_surface.width,
            layout.pane_surface.height,
        ));
        // The integration list covers this row; the shallower toast settings do not.
        let point = (52, 6);
        let x = point.0 - 1 - layout.pane_surface.x;
        let y = point.1 - layout.pane_surface.y;
        for row in (0..buffer.area.height).filter(|&row| row != y) {
            buffer.set_string(0, row, "한글 ".repeat(15), Style::default());
        }
        let style = Style::default()
            .fg(ratatui::style::Color::Yellow)
            .add_modifier(Modifier::ITALIC);
        buffer.set_string(x, y, "界z", style);
        surface.frame = FrameData::from_ratatui_buffer(&buffer, surface.frame.cursor.take());
        // Model a pane table with more entries than fit on the composed screen.
        let unused = usize::from(SIZE.0) * usize::from(SIZE.1);
        surface.frame.hyperlinks.resize(unused, String::new());
        surface.frame.hyperlinks.push(LINK.into());
        surface.frame.cells[usize::from(y) * usize::from(buffer.area.width) + usize::from(x)]
            .hyperlink = Some(unused as u32);
        add_main_image(&mut surface, layout, point, 7);
        state.set_pane_surface(surface);
        (state, point)
    };

    let (mut fast, point) = make_state();
    let (mut full, _) = make_state();
    let baseline = fast.compose(SIZE.0, SIZE.1).unwrap();
    let reference = full.compose(SIZE.0, SIZE.1).unwrap();
    assert_eq!(baseline.frame, reference.frame);
    let linked_index = usize::from(point.1) * usize::from(SIZE.0) + usize::from(point.0 - 1);
    assert_eq!(baseline.frame.hyperlinks, [LINK]);
    assert_eq!(baseline.frame.cells[linked_index].hyperlink, None);
    assert!(!is_placed(&baseline.graphics.into_inline_bytes(), point));
    let taller = fast.hits.settings_popup.height;
    for state in [&mut fast, &mut full] {
        let outcome = state.handle_raw_events(vec![RawInputEvent::Key(
            crate::input::TerminalKey::new(KeyCode::Left, KeyModifiers::NONE),
        )]);
        assert!(outcome.overlay_only);
    }

    let patch = fast
        .overlay_patch(SIZE.0, SIZE.1)
        .expect("shrinking settings patch");
    let expected = full.compose(SIZE.0, SIZE.1).unwrap();
    assert!(fast.hits.settings_popup.height < taller);
    assert_eq!(fast.hits.settings_popup, full.hits.settings_popup);
    assert_eq!(fast.hits.settings_choices, full.hits.settings_choices);
    let mut encoder = crate::protocol::render_ansi::BlitEncoder::new();
    let encoded = encoder.encode(&baseline.frame, false);
    encoder.commit(baseline.frame, encoded);
    let encoded = encoder
        .encode_patch(&patch.rows, patch.cursor.clone(), false)
        .unwrap();
    assert_eq!(encoded.bytes, encoder.encode(&expected.frame, false).bytes);
    assert!(String::from_utf8_lossy(&encoded.bytes).contains(LINK));
    assert!(encoder.commit_patch(&patch.rows, patch.cursor, encoded));
    assert!(encoder.is_current(&expected.frame));
    let restored = &expected.frame.cells[linked_index];
    assert_eq!(restored.symbol.as_str(), "界");
    assert_eq!(restored.hyperlink, Some(0));
    assert_eq!(restored.modifier, (Modifier::DIM | Modifier::ITALIC).bits());
    let graphics = fast.retained_graphics_output().into_inline_bytes();
    assert!(is_placed(&graphics, point));
    assert_eq!(graphics, expected.graphics.into_inline_bytes());
}

#[test]
fn notifications_and_clipboard_feedback_only_cover_their_drawn_corners() {
    use crate::config::{ToastClipboardPosition as Clipboard, ToastHerdrPosition as Toast};
    for (cols, rows) in [(106, 40), (40, 24)] {
        for position in [
            Toast::TopLeft,
            Toast::TopRight,
            Toast::BottomLeft,
            Toast::BottomRight,
        ] {
            let mut state =
                ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
            state.sidebar_collapsed = true;
            state.set_snapshot(Box::new(snapshot()));
            state.set_pane_surface(surface());
            state.visible_notification = Some(ClientVisibleNotification {
                endpoint_id: ClientEndpointId::Local,
                event: SemanticNotification {
                    kind: SemanticNotificationKind::Custom,
                    title: "notice".into(),
                    body: Some("body".into()),
                    sound: None,
                    agent: None,
                    workspace_id: None,
                    tab_id: None,
                    pane_id: None,
                    position: Some(position),
                },
                deadline: std::time::Instant::now(),
            });
            state.compose(cols, rows).unwrap();
            let rect = state.hits.notification_toast;
            assert_graphics_cover(&mut state, rect, cols, rows);
        }
        for position in [
            Clipboard::TopLeft,
            Clipboard::TopCenter,
            Clipboard::TopRight,
            Clipboard::BottomLeft,
            Clipboard::BottomCenter,
            Clipboard::BottomRight,
        ] {
            let mut state =
                ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
            state.sidebar_collapsed = true;
            state.config.clipboard_toast_position = position;
            state.set_snapshot(Box::new(snapshot()));
            state.set_pane_surface(surface());
            state.copy_feedback = Some(crate::app::state::CopyFeedback {
                message: "copied".into(),
            });
            let layout = state.layout(cols, rows);
            let area = if layout.mobile_header.is_empty() {
                layout.pane_surface
            } else {
                Rect::new(0, 0, cols, rows)
            };
            let mut buffer = Buffer::empty(Rect::new(0, 0, cols, rows));
            let rect = crate::ui::render_copy_feedback_buffer(
                &mut buffer,
                area,
                state.copy_feedback.as_ref().unwrap(),
                0,
                position,
                &state.config.palette,
            );
            assert_graphics_cover(&mut state, rect, cols, rows);
        }
    }
}

#[test]
fn endpoint_notice_and_multiline_diagnostic_cover_the_actual_rows() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    state.visible_endpoint_notice = Some(ClientVisibleEndpointNotice {
        key: ClientEndpointNoticeKey {
            boot_id: "boot-1".into(),
            kind: ClientEndpointNoticeKind::Rejected,
            code: "test".into(),
        },
        title: "error".into(),
        body: "body".into(),
        deadline: std::time::Instant::now(),
    });
    state.compose(106, 20).unwrap();
    let rect = state.hits.notification_toast;
    assert_graphics_cover(&mut state, rect, 106, 20);
    state.visible_endpoint_notice = None;
    state.config_diagnostic = Some("first\nsecond warning".into());
    assert_graphics_cover(&mut state, Rect::new(90, 1, 16, 1), 106, 20);
}

#[test]
fn every_dialog_and_menu_occludes_its_panel_not_the_whole_screen() {
    let palette = ClientShellConfig::from_config(&Config::default()).palette;
    let overlays = vec![
        ClientShellOverlay::Onboarding,
        ClientShellOverlay::ProductAnnouncement(crate::app::state::ProductAnnouncementState {
            version: "1".into(),
            id: "test".into(),
            title: "news".into(),
            body: "body".into(),
            scroll: 0,
            preview: false,
        }),
        ClientShellOverlay::ReleaseNotes(crate::app::state::ReleaseNotesState {
            version: "1".into(),
            body: "body".into(),
            scroll: 0,
            preview: false,
        }),
        ClientShellOverlay::Rename(ClientRenameOverlay {
            title: "rename",
            input: "name".into(),
            target: ClientRenameTarget::Pane {
                pane_id: "pane_1".into(),
            },
        }),
        ClientShellOverlay::ConfirmClose(ClientConfirmCloseOverlay {
            workspace_id: "ws_1".into(),
            close_group: false,
            tab_target: None,
            title: "close".into(),
            detail: "confirm".into(),
        }),
        ClientShellOverlay::Help(ClientHelpOverlay {
            query: TextEditor::default(),
            search_focused: false,
            scroll: 0,
        }),
        ClientShellOverlay::Navigator(ClientNavigatorOverlay {
            query: TextEditor::default(),
            search_focused: false,
            selected: None,
            scroll: 0,
            filter: None,
            model: Default::default(),
        }),
        ClientShellOverlay::WorktreeCreate(ClientWorktreeCreateOverlay {
            source_workspace_id: "ws_1".into(),
            repo_name: "repo".into(),
            branch: "branch".into(),
            checkout_path: "path".into(),
            error: None,
            creating: false,
        }),
        ClientShellOverlay::WorktreeOpen(ClientWorktreeOpenOverlay::new("ws_1".into(), Vec::new())),
        ClientShellOverlay::WorktreeRemove(ClientWorktreeRemoveOverlay {
            workspace_id: "ws_1".into(),
            path: "path".into(),
            error: None,
            removing: false,
            force_confirmation: false,
        }),
        ClientShellOverlay::ContextMenu(ClientContextMenuOverlay {
            target: ClientContextMenuTarget::Tab {
                tab_id: "tab_1".into(),
                workspace_id: "ws_1".into(),
            },
            x: 35,
            y: 8,
            highlighted: 0,
        }),
        ClientShellOverlay::GlobalMenu(ClientGlobalMenuOverlay { highlighted: 0 }),
        ClientShellOverlay::Settings(ClientSettingsOverlay {
            section: ClientSettingsSection::Theme,
            selected: 0,
            original_theme_name: String::new(),
            theme_preview: None,
            original_palette: palette,
            integrations: Vec::new(),
            integration_messages: Vec::new(),
            loading_integrations: false,
            installing_integrations: false,
        }),
    ];
    for overlay in overlays {
        let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
        state.set_snapshot(Box::new(snapshot()));
        state.set_pane_surface(surface());
        state.compose(106, 40).unwrap();
        let layout = state.layout(106, 40);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 106, 40));
        let snapshot = state.snapshot.as_deref().unwrap();
        let view = render::OverlayView {
            overlay: &overlay,
            snapshot,
            endpoints: &state.endpoints,
            active_endpoint_id: &state.active_endpoint_id,
            keybinds: &state.config.keybinds,
            palette: &state.config.palette,
            launcher: state.hits.global_launcher,
        };
        let overlay_layout = view.layout(buffer.area).unwrap();
        render::dim_overlay_backdrop(&mut buffer, &overlay);
        let rendered = view.paint(&mut buffer, overlay_layout).unwrap();
        let area = rendered.area;
        assert!(!area.is_empty(), "{overlay:?}");
        let covered = area.intersection(layout.pane_surface);
        let outside = (layout.pane_surface.y..layout.pane_surface.bottom())
            .find_map(|y| {
                (layout.pane_surface.x..layout.pane_surface.right())
                    .find(|&x| !area.contains((x, y).into()))
                    .map(|x| (x, y))
            })
            .unwrap();
        let mut surface = surface();
        add_main_image(&mut surface, layout, outside, 1);
        let border = (!covered.is_empty()).then(|| (covered.right() - 1, covered.bottom() - 1));
        if let Some(border) = border {
            add_main_image(&mut surface, layout, border, 2);
        }
        state.set_pane_surface(surface);
        state.compose(106, 40).unwrap();
        state.overlay = Some(overlay);
        let frame = state.compose(106, 40).unwrap();
        assert!(
            is_placed(&frame.graphics.clone().into_inline_bytes(), outside),
            "{:?}",
            state.overlay
        );
        if let Some(border) = border {
            assert!(
                !is_placed(&frame.graphics.clone().into_inline_bytes(), border),
                "{:?}",
                state.overlay
            );
            assert!(
                String::from_utf8_lossy(&frame.graphics.clone().into_inline_bytes())
                    .contains("a=d,d=i")
            );
        }
        state.overlay = None;
        let restored = state.compose(106, 40).unwrap();
        assert!(is_placed(
            &restored.graphics.clone().into_inline_bytes(),
            outside
        ));
        if let Some(border) = border {
            assert!(is_placed(
                &restored.graphics.clone().into_inline_bytes(),
                border
            ));
        }
        assert!(
            !String::from_utf8_lossy(&restored.graphics.clone().into_inline_bytes())
                .contains("a=t")
        );
    }
}

#[test]
fn selection_copy_cursor_and_search_hide_only_the_highlighted_images() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    let layout = state.layout(106, 20);
    let mut surface = surface();
    surface.panes[0].scroll = Some(crate::protocol::PaneSurfaceScrollMetrics {
        offset_from_bottom: 0,
        max_offset_from_bottom: 0,
        viewport_rows: 2,
    });
    let points = [(0, 0), (1, 1), (2, 0), (3, 0)]
        .map(|(x, y)| (layout.pane_surface.x + x, layout.pane_surface.y + y));
    for (id, point) in points.iter().enumerate() {
        add_main_image(&mut surface, layout, *point, id as u32 + 1);
    }
    state.set_pane_surface(surface);
    state.compose(106, 20).unwrap();
    assert!(state.enter_copy_mode(&mut ClientShellInput::default()));
    state.selection = Some(crate::selection::Selection::absolute_range(
        "pane_1".into(),
        (0, 0),
        (0, 0),
    ));
    state
        .copy_mode
        .as_mut()
        .unwrap()
        .search_matches
        .push(crate::api::schema::PaneTextRange {
            start: crate::api::schema::PaneTextPoint { row: 0, col: 2 },
            end: crate::api::schema::PaneTextPoint { row: 0, col: 2 },
        });
    let frame = state.compose(106, 20).unwrap();
    for point in &points[..3] {
        assert!(
            !is_placed(&frame.graphics.clone().into_inline_bytes(), *point),
            "{point:?}"
        );
    }
    assert!(is_placed(
        &frame.graphics.clone().into_inline_bytes(),
        points[3]
    ));
    state.mode = ClientShellMode::Terminal;
    state.copy_mode = None;
    state.selection = None;
    let frame = state.compose(106, 20).unwrap();
    for point in points {
        assert!(is_placed(
            &frame.graphics.clone().into_inline_bytes(),
            point
        ));
    }
    assert!(!String::from_utf8_lossy(&frame.graphics.clone().into_inline_bytes()).contains("a=t"));
}

#[test]
fn mobile_switcher_still_hides_the_entire_underlying_surface() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    let layout = state.layout(40, 24);
    let point = (layout.pane_surface.x, layout.pane_surface.y);
    let mut surface = surface();
    add_main_image(&mut surface, layout, point, 1);
    state.set_pane_surface(surface);
    let frame = state.compose(40, 24).unwrap();
    assert!(is_placed(
        &frame.graphics.clone().into_inline_bytes(),
        point
    ));
    state.mode = ClientShellMode::Navigate;
    let frame = state.compose(40, 24).unwrap();
    assert!(!is_placed(
        &frame.graphics.clone().into_inline_bytes(),
        point
    ));
    assert!(
        String::from_utf8_lossy(&frame.graphics.clone().into_inline_bytes()).contains("a=d,d=i")
    );
    state.mode = ClientShellMode::Terminal;
    let frame = state.compose(40, 24).unwrap();
    assert!(is_placed(
        &frame.graphics.clone().into_inline_bytes(),
        point
    ));
    assert!(!String::from_utf8_lossy(&frame.graphics.clone().into_inline_bytes()).contains("a=t"));
}

#[test]
fn popup_terminal_keeps_own_graphics_and_hides_only_background_overlap() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface_with_popup());
    state.compose(106, 20).unwrap();
    let popup = state.hits.popup.clone().unwrap();
    let layout = state.layout(106, 20);
    let outside = (layout.pane_surface.x, layout.pane_surface.y);
    let border = (popup.rect.x, popup.rect.y);
    let inside = (popup.inner_rect.x, popup.inner_rect.y);
    let mut surface = surface_with_popup();
    add_main_image(&mut surface, layout, outside, 1);
    add_main_image(&mut surface, layout, border, 2);
    let (asset, placement) = image(
        SurfaceGraphicsTarget::Popup {
            terminal_id: "terminal-popup".into(),
        },
        0,
        0,
        3,
    );
    surface.graphics.assets.push(asset);
    surface.graphics.placements.push(placement);
    state.set_pane_surface(surface);
    let frame = state.compose(106, 20).unwrap();
    assert!(is_placed(
        &frame.graphics.clone().into_inline_bytes(),
        outside
    ));
    assert!(!is_placed(
        &frame.graphics.clone().into_inline_bytes(),
        border
    ));
    assert!(is_placed(
        &frame.graphics.clone().into_inline_bytes(),
        inside
    ));
    state.overlay = Some(ClientShellOverlay::Onboarding);
    let frame = state.compose(106, 20).unwrap();
    assert!(is_placed(
        &frame.graphics.clone().into_inline_bytes(),
        outside
    ));
    assert!(!is_placed(
        &frame.graphics.clone().into_inline_bytes(),
        inside
    ));
    state.overlay = None;
    let frame = state.compose(106, 20).unwrap();
    assert!(is_placed(
        &frame.graphics.clone().into_inline_bytes(),
        inside
    ));
    assert!(!String::from_utf8_lossy(&frame.graphics.clone().into_inline_bytes()).contains("a=t"));
}

#[test]
fn copy_cursor_patch_moves_image_occlusion_like_full_composition() {
    let new_state = || {
        let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
        state.set_snapshot(Box::new(snapshot()));
        let layout = state.layout(106, 20);
        let mut surface = surface();
        surface.panes[0].scroll = Some(crate::protocol::PaneSurfaceScrollMetrics {
            offset_from_bottom: 0,
            max_offset_from_bottom: 0,
            viewport_rows: 2,
        });
        for x in 1..=2 {
            add_main_image(
                &mut surface,
                layout,
                (layout.pane_surface.x + x, layout.pane_surface.y + 1),
                u32::from(x),
            );
        }
        state.set_pane_surface(surface);
        state.compose(106, 20).unwrap();
        assert!(state.enter_copy_mode(&mut ClientShellInput::default()));
        let screen = state.compose(106, 20).unwrap().frame;
        (state, screen)
    };
    let (mut patched, screen) = new_state();
    let (mut full, _) = new_state();
    for state in [&mut patched, &mut full] {
        let input = state.handle_input_bytes(b"l");
        assert!(input.repaint && input.decoration_only);
    }
    let patch = patched
        .decoration_patch(106, 20)
        .expect("incremental copy cursor");
    let expected = full.compose(106, 20).unwrap();
    assert_eq!(
        apply_composed_surface_patch(&screen, patch).unwrap(),
        expected.frame
    );
    assert_eq!(
        patched.retained_graphics_output().into_inline_bytes(),
        expected.graphics.into_inline_bytes()
    );
}

#[test]
fn image_surface_update_matches_a_complete_composition() {
    let new_state = || {
        let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
        state.set_snapshot(Box::new(snapshot()));
        state
    };
    let (mut updated, mut composed) = (new_state(), new_state());
    let layout = updated.layout(106, 20);
    let origin = (layout.pane_surface.x, layout.pane_surface.y);
    let mut base = surface();
    add_main_image(&mut base, layout, origin, 1);
    let mut screen = None;
    for state in [&mut updated, &mut composed] {
        state.set_pane_surface(base.clone());
        screen = state.compose(106, 20);
    }
    let mut screen = screen.unwrap().frame;

    // Text next to the image, then a moved image with a new one, then no images.
    let mut next = base;
    next.graphics.assets.clear();
    for step in 0..3 {
        next.surface_revision += 1;
        next.frame.cells[1].symbol = format!("{step}").into();
        next.frame.cursor.as_mut().unwrap().x = step;
        match step {
            1 => {
                next.graphics.placements[0].y = 1;
                add_main_image(&mut next, layout, (origin.0 + 2, origin.1), 2);
            }
            2 => next.graphics = Default::default(),
            _ => {}
        }
        let patch = updated
            .apply_pane_surface_update(&mut next.clone())
            .expect("retained update");
        assert!(patch.rows.len() <= 1, "only changed text is repainted");
        let graphics = updated.retained_graphics_output();
        composed.set_pane_surface(next.clone());
        let expected = composed.compose(106, 20).unwrap();
        screen = apply_composed_surface_patch(&screen, patch).unwrap();
        assert_eq!(screen, expected.frame, "step {step}");
        assert_eq!(
            graphics.into_inline_bytes(),
            expected.graphics.into_inline_bytes(),
            "step {step}"
        );
        next.graphics.assets.clear();
    }

    // An overlay needs the complete composition and must receive the whole scene.
    next.surface_revision += 1;
    add_main_image(&mut next, layout, origin, 3);
    updated.overlay = Some(ClientShellOverlay::Onboarding);
    let before = next.clone();
    assert!(updated.apply_pane_surface_update(&mut next).is_none());
    assert_eq!(next, before);
}

#[test]
fn image_surface_update_keeps_covered_images_hidden() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    let layout = state.layout(106, 20);
    let origin = (layout.pane_surface.x, layout.pane_surface.y);
    let mut surface = surface();
    add_main_image(&mut surface, layout, origin, 1);
    state.set_pane_surface(surface.clone());
    state.compose(106, 20).unwrap();
    // The composed frame decides what covers images until the next composition.
    state
        .last_occlusion
        .cover(Rect::new(origin.0, origin.1, 1, 1));
    surface.graphics.assets.clear();
    surface.surface_revision += 1;
    surface.frame.cells[3].symbol = "x".into();
    assert!(state.apply_pane_surface_update(&mut surface).is_some());
    let bytes = state.retained_graphics_output().into_inline_bytes();
    assert!(!is_placed(&bytes, origin));
}

#[test]
fn image_update_that_cannot_be_presented_keeps_its_upload() {
    let mut client = crate::client::state::ClientState::test_new();
    client.kitty_graphics_enabled = true;
    let state = client.shell.as_mut().unwrap();
    state.set_snapshot(Box::new(snapshot()));
    let layout = state.layout(106, 20);
    let mut surface = surface();
    state.set_pane_surface(surface.clone());
    let frame = state.compose(106, 20).unwrap();
    surface.surface_revision += 1;
    let origin = (layout.pane_surface.x, layout.pane_surface.y);
    add_main_image(&mut surface, layout, origin, 1);
    let patch = state.apply_pane_surface_update(&mut surface).unwrap();

    // Nothing was presented yet, so the rows have no frame to patch.
    let mut output = Vec::new();
    assert!(!client
        .present_surface_patch_to(&mut output, patch.clone(), true)
        .unwrap());
    assert!(output.is_empty());
    assert!(client.try_present_frame_to(&mut output, frame));

    output.clear();
    assert!(client
        .present_surface_patch_to(&mut output, patch, true)
        .unwrap());
    let text = String::from_utf8_lossy(&output);
    let (begin, upload, end) = (
        text.find("\x1b[?2026h").unwrap(),
        text.find("a=t").unwrap(),
        text.find("\x1b[?2026l").unwrap(),
    );
    assert!(begin < upload && upload < end);
}
