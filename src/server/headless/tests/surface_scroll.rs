use super::*;

fn scrolling_lines(range: std::ops::Range<usize>) -> Vec<u8> {
    range
        .map(|n| {
            format!(
                "build step {n:>3}: compiled module_{n} in {}ms\r\n",
                n * 7 % 97
            )
        })
        .collect::<String>()
        .into_bytes()
}

fn apply_rows(frame: &mut FrameData, rows: &[crate::protocol::PaneSurfacePatchRow]) {
    for row in rows {
        let start = usize::from(row.y) * usize::from(frame.width) + usize::from(row.x);
        frame.cells[start..start + row.cells.len()].clone_from_slice(&row.cells);
    }
}

#[tokio::test]
async fn surface_scroll_sends_scrolling_output_as_a_shift_and_new_rows() {
    let (mut server, _control_rx, render_rx, pane_id) =
        retained_test_server_with_control(&scrolling_lines(0..40));
    server
        .clients
        .get_mut(&1)
        .expect("scroll client")
        .render_state
        .enable_surface_scroll(true);
    server.render_and_stream();
    let mut decoder = protocol::surface_reuse::Decoder::new(false, true);
    let ServerMessage::PaneSurface(mut shell) = decoder
        .decode(read_server_message(
            render_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        ))
        .expect("initial surface")
    else {
        panic!("expected the initial pane surface");
    };

    write_shared_test_pane(&mut server, pane_id, &scrolling_lines(40..42));
    assert!(server.render_retained_pane_surface_and_stream(&HashSet::from([pane_id])));
    let bytes = render_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let message = read_server_message(bytes.clone());
    assert!(matches!(
        &message,
        ServerMessage::EndpointControl { kind, .. } if kind == protocol::surface_scroll::MESSAGE_KIND
    ));

    // The decoder hands the client shell an ordinary patch that reaches the
    // server's committed surface exactly.
    let ServerMessage::PaneSurfacePatch(patch) = decoder.decode(message).expect("scroll decode")
    else {
        panic!("expected an expanded pane patch");
    };
    apply_rows(&mut shell.frame, &patch.rows);
    let committed = server.clients[&1]
        .render_state
        .last_pane_surface()
        .expect("committed surface");
    assert_eq!(shell.frame.cells, committed.frame.cells);
    assert!(frame_text(&shell.frame).contains("module_41"));

    let expanded = HeadlessServer::frame_server_message(&ServerMessage::PaneSurfacePatch(patch))
        .expect("expanded frame");
    assert!(
        bytes.len() * 4 < expanded.len(),
        "scroll frame {} should be far smaller than the rows it replaces {}",
        bytes.len(),
        expanded.len()
    );
    shutdown_test_runtimes(&mut server);
}

#[tokio::test]
async fn surface_scroll_is_not_sent_to_a_peer_that_did_not_negotiate_it() {
    let (mut server, _control_rx, render_rx, pane_id) =
        retained_test_server_with_control(&scrolling_lines(0..40));
    server.render_and_stream();
    let _ = render_rx.recv_timeout(Duration::from_secs(1)).unwrap();

    write_shared_test_pane(&mut server, pane_id, &scrolling_lines(40..42));
    assert!(server.render_retained_pane_surface_and_stream(&HashSet::from([pane_id])));
    let message = read_server_message(render_rx.recv_timeout(Duration::from_secs(1)).unwrap());
    assert!(matches!(message, ServerMessage::PaneSurfacePatch(_)));
    shutdown_test_runtimes(&mut server);
}

fn viewport_test_server(
    bytes: &[u8],
) -> (
    HeadlessServer,
    std::sync::mpsc::Receiver<Vec<u8>>,
    std::sync::mpsc::Receiver<Vec<u8>>,
    crate::layout::PaneId,
) {
    let mut server = test_headless_server();
    let mut workspace = crate::workspace::Workspace::test_new("history");
    let pane = workspace.focused_pane_id().expect("focused pane");
    workspace.insert_test_runtime(
        pane,
        crate::terminal::TerminalRuntime::test_with_scrollback_bytes(80, 24, 1024 * 1024, bytes),
    );
    server.app.state.workspaces = vec![workspace];
    server.app.state.active = Some(0);
    server.app.state.selected = 0;
    server.app.state.mode = crate::app::Mode::Terminal;
    server.app.state.pane_scrollbars = true;
    server.app.state.ensure_test_terminals();
    let (control, render) = connect_test_shell(&mut server, 1, 80, 24);
    (server, control, render, pane)
}

fn wheel_input(pane_id: &str, kind: protocol::ClientMouseKind) -> ServerEvent {
    ServerEvent::ClientShellPaneInput {
        client_id: 1,
        pane_id: pane_id.into(),
        events: vec![protocol::ClientPaneInputEvent::Mouse {
            kind,
            position: protocol::ClientMousePosition::Cell { column: 1, row: 1 },
            geometry: None,
            modifiers: 0,
            lines: 1,
        }],
    }
}

fn scroll_request(
    pane_id: &str,
    offset_from_bottom: u64,
) -> (api::ApiRequestMessage, std::sync::mpsc::Receiver<String>) {
    let (respond_to, response) = std::sync::mpsc::channel();
    (
        api::ApiRequestMessage {
            request: api::schema::Request {
                id: "scroll-test".into(),
                method: api::schema::Method::PaneScroll(api::schema::PaneScrollParams {
                    pane_id: pane_id.into(),
                    offset_from_bottom,
                }),
            },
            respond_to,
            response_write_complete: None,
        },
        response,
    )
}

fn compare_retained_with_full(
    server: &mut HeadlessServer,
    client_id: u64,
    retained: &protocol::PaneSurfaceFrame,
) {
    let target = server.shell_target_for_client(client_id);
    let client = &server.clients[&client_id];
    let (cols, rows) = client.terminal_size;
    let full = crate::server::client_shell::render_pane_surface(
        &mut server.app,
        target,
        Rect::new(0, 0, cols, rows),
        false,
        false,
        client.cell_size,
        &client.shell_graphics_delivery,
        client_id,
    )
    .expect("full surface at the same geometry");
    assert_eq!(retained.frame, full.frame);
    assert_eq!(retained.panes, full.panes);
    assert_eq!(retained.splits, full.splits);
    assert_eq!(retained.graphics, full.graphics);
}

#[tokio::test]
async fn viewport_scroll_retains_two_geometry_specific_surfaces() {
    const URI: &str = "https://example.com/build";
    let linked_lines = (0..64)
        .map(|n| {
            let ch = char::from(b'a' + n as u8 % 26);
            let text = ch.to_string().repeat(30);
            format!("{n:03} {text} \x1b]8;;{URI}\x1b\\한글 🙂❤️ build\x1b]8;;\x1b\\\r\n")
        })
        .collect::<String>();
    let (mut server, _large_control, large_render, pane) =
        viewport_test_server(linked_lines.as_bytes());
    let pane_id = server.app.public_pane_id(0, pane).expect("public pane");
    let (_small_control, small_render) = connect_test_shell(&mut server, 2, 61, 15);
    assert!(server.promote_client_to_foreground(1));
    server
        .clients
        .get_mut(&1)
        .unwrap()
        .render_state
        .enable_surface_scroll(true);
    server.render_and_stream();
    let mut decoder = protocol::surface_reuse::Decoder::new(false, true);
    let mut large = recv_pane_surface(&large_render, "large viewport");
    let mut small = recv_pane_surface(&small_render, "small viewport");
    decoder
        .decode(ServerMessage::PaneSurface(large.clone()))
        .expect("seed scroll decoder");
    assert_ne!(large.panes[0].inner_rect, small.panes[0].inner_rect);
    for surface in [&large, &small] {
        assert_eq!(surface.frame.hyperlinks, [URI]);
        assert!(surface.panes[0].scrollbar_rect.is_some());
    }
    let _ = server.app.render_dirty.take();

    for offset in [2, 1, 0] {
        let mut needs_full = false;
        if offset == 2 {
            for _ in 0..2 {
                server
                    .server_event_tx
                    .try_send(wheel_input(&pane_id, protocol::ClientMouseKind::ScrollUp))
                    .expect("queue wheel event");
            }
            needs_full |= server.drain_server_events();
        } else if offset == 1 {
            needs_full |= server
                .handle_server_event(wheel_input(&pane_id, protocol::ClientMouseKind::ScrollDown));
        } else {
            let (request, response) = scroll_request(&pane_id, offset);
            needs_full |= server.handle_client_shell_api_request(1, request);
            let response: api::schema::SuccessResponse =
                serde_json::from_str(&response.try_recv().expect("scroll response"))
                    .expect("successful pane scroll");
            let api::schema::ResponseResult::PaneInfo { pane } = response.result else {
                panic!("scroll must return pane info");
            };
            assert_eq!(pane.scroll.expect("scroll info").offset_from_bottom, offset);
        }

        let request = server.app.render_dirty.take();
        assert!(!request.generic);
        assert_eq!(request.pty_sources, HashSet::from([pane]));
        crate::pane::RENDER_CELL_READS.set(0);
        assert_eq!(
            server.stream_render_request(&request.pty_sources, needs_full),
            SurfaceRenderOutcome::Retained
        );
        // Both observers share the newly exposed top rows when going back. On
        // returning toward live output their different bottoms each need one row.
        assert_eq!(
            crate::pane::RENDER_CELL_READS.get(),
            usize::from(large.panes[0].inner_rect.width) * 2
        );
        let large_message =
            read_server_message(large_render.try_recv().expect("large scroll patch"));
        assert!(matches!(
            &large_message,
            ServerMessage::EndpointControl { kind, .. } if kind == protocol::surface_scroll::MESSAGE_KIND
        ));
        let ServerMessage::PaneSurfacePatch(large_patch) = decoder
            .decode(large_message)
            .expect("decode viewport shift")
        else {
            panic!("scroll must decode to a pane patch");
        };
        let ServerMessage::PaneSurfacePatch(small_patch) =
            read_server_message(small_render.try_recv().expect("small scroll patch"))
        else {
            panic!("non-negotiating client must receive an ordinary pane patch");
        };
        for (client_id, surface, patch) in
            [(1, &mut large, large_patch), (2, &mut small, small_patch)]
        {
            assert_eq!(patch.base_surface_revision, surface.surface_revision);
            assert_eq!(patch.surface_revision, surface.surface_revision + 1);
            assert_eq!(patch.panes[0].scroll.unwrap().offset_from_bottom, offset);
            apply_rows(&mut surface.frame, &patch.rows);
            surface.frame.cursor = patch.cursor;
            surface.panes = patch.panes;
            surface.surface_revision = patch.surface_revision;
            compare_retained_with_full(&mut server, client_id, surface);
        }
        assert_eq!(
            large
                .frame
                .cursor
                .as_ref()
                .is_some_and(|cursor| cursor.visible),
            offset == 0
        );
        assert!(large_render.try_recv().is_err());
        assert!(small_render.try_recv().is_err());
    }
    shutdown_test_runtimes(&mut server);
}

fn receive_viewport_update(
    server: &HeadlessServer,
    render: &std::sync::mpsc::Receiver<Vec<u8>>,
    decoder: &mut protocol::surface_reuse::Decoder,
    surface: &mut protocol::PaneSurfaceFrame,
) -> bool {
    let message = read_server_message(render.try_recv().expect("viewport update"));
    let compact = matches!(
        &message,
        ServerMessage::EndpointControl { kind, .. } if kind == protocol::surface_scroll::MESSAGE_KIND
    );
    match decoder.decode(message).expect("decode viewport update") {
        ServerMessage::PaneSurfacePatch(patch) => {
            assert_eq!(patch.base_surface_revision, surface.surface_revision);
            apply_rows(&mut surface.frame, &patch.rows);
            surface.frame.cursor = patch.cursor;
            for updated in patch.panes {
                let pane = surface
                    .panes
                    .iter_mut()
                    .find(|pane| pane.pane_id == updated.pane_id)
                    .expect("patched pane");
                *pane = updated;
            }
            surface.surface_revision = patch.surface_revision;
        }
        ServerMessage::PaneSurface(next) => *surface = next,
        other => panic!("unexpected viewport message: {other:?}"),
    }
    assert_eq!(
        &*surface,
        server.clients[&1]
            .render_state
            .last_pane_surface()
            .expect("committed surface")
    );
    compact
}

#[tokio::test]
async fn clean_viewport_moves_read_only_exposed_rows_with_or_without_scroll_codec() {
    const URI: &str = "https://example.com";
    let lines = (0..88)
        .map(|n| {
            format!("{n:03} \x1b[41m한글 ❤️ 🙂\x1b[0m \x1b]8;;{URI}\x1b\\linked\x1b]8;;\x1b\\\r\n")
        })
        .collect::<String>();
    for negotiated in [true, false] {
        let (mut server, _control, render, _) = viewport_test_server(lines.as_bytes());
        server
            .clients
            .get_mut(&1)
            .unwrap()
            .render_state
            .enable_surface_scroll(negotiated);
        server.render_and_stream();
        let mut surface = recv_pane_surface(&render, "live viewport");
        let pane_id = surface.panes[0].pane_id.clone();
        let width = usize::from(surface.panes[0].inner_rect.width);
        let height = usize::from(surface.panes[0].inner_rect.height);
        let max = surface.panes[0].scroll.unwrap().max_offset_from_bottom;
        let mut decoder = protocol::surface_reuse::Decoder::new(false, negotiated);
        decoder
            .decode(ServerMessage::PaneSurface(surface.clone()))
            .unwrap();

        for (offset, rows) in [(1, 1), (4, 3), (3, 1), (0, 3), (max, height), (0, height)] {
            let (request, _) = scroll_request(&pane_id, offset);
            let needs_full = server.handle_client_shell_api_request(1, request);
            let dirty = server.app.render_dirty.take();
            crate::pane::RENDER_CELL_READS.set(0);
            let outcome = server.stream_render_request(&dirty.pty_sources, needs_full);
            let reads = crate::pane::RENDER_CELL_READS.get();
            if rows < height {
                assert_eq!(outcome, SurfaceRenderOutcome::Retained);
                assert_eq!(reads, width * rows);
            } else {
                assert_eq!(outcome, SurfaceRenderOutcome::Full);
                assert!(reads >= width * height);
            }
            let compact = receive_viewport_update(&server, &render, &mut decoder, &mut surface);
            assert!(!compact || negotiated);
            if rows < height {
                assert_eq!(compact, negotiated);
            }
            compare_retained_with_full(&mut server, 1, &surface);

            if offset == 1 {
                // A subsequent full-render request may reuse the cells, but
                // must not send an update or resurrect the prior viewport.
                server.render_and_stream();
                assert!(render.try_recv().is_err());
                assert_eq!(
                    server.clients[&1].render_state.last_pane_surface(),
                    Some(&surface)
                );
            }
        }
        shutdown_test_runtimes(&mut server);
    }
}

#[tokio::test]
async fn viewport_moves_with_new_pty_output_do_not_reuse_old_rows() {
    let (mut server, _control, render, pane) = viewport_test_server(&scrolling_lines(0..88));
    server.render_and_stream();
    let mut surface = recv_pane_surface(&render, "live viewport");
    let pane_id = surface.panes[0].pane_id.clone();
    let mut decoder = protocol::surface_reuse::Decoder::new(false, false);
    decoder
        .decode(ServerMessage::PaneSurface(surface.clone()))
        .unwrap();
    let (request, _) = scroll_request(&pane_id, 1);
    let needs_full = server.handle_client_shell_api_request(1, request);
    write_shared_test_pane(&mut server, pane, &scrolling_lines(88..90));
    let dirty = server.app.render_dirty.take();
    crate::pane::RENDER_CELL_READS.set(0);
    let _ = server.stream_render_request(&dirty.pty_sources, needs_full);
    assert!(crate::pane::RENDER_CELL_READS.get() > usize::from(surface.panes[0].inner_rect.width));
    let initial_revision = surface.panes[0].content_revision;
    receive_viewport_update(&server, &render, &mut decoder, &mut surface);
    assert!(surface.panes[0].content_revision > initial_revision);
    assert!(surface.panes[0].scroll.unwrap().offset_from_bottom > 0);
    compare_retained_with_full(&mut server, 1, &surface);

    let scrolled_revision = surface.panes[0].content_revision;
    write_shared_test_pane(&mut server, pane, &scrolling_lines(90..93));
    let _ = server.stream_render_request(&HashSet::from([pane]), false);
    receive_viewport_update(&server, &render, &mut decoder, &mut surface);
    assert!(surface.panes[0].content_revision > scrolled_revision);
    assert!(surface.panes[0].scroll.unwrap().offset_from_bottom > 0);
    compare_retained_with_full(&mut server, 1, &surface);
    shutdown_test_runtimes(&mut server);
}

#[tokio::test]
async fn viewport_scroll_from_smaller_shell_still_claims_geometry() {
    let (mut server, _large_control, large_render, pane) =
        viewport_test_server(&scrolling_lines(0..60));
    let pane_id = server.app.public_pane_id(0, pane).expect("public pane");
    let tab_id = server.app.public_tab_id(0, 0).expect("public tab");
    let (_small_control, small_render) = connect_test_shell(&mut server, 2, 61, 15);
    server.render_and_stream();
    let large = recv_pane_surface(&large_render, "large viewport");
    let small = recv_pane_surface(&small_render, "small viewport");
    assert_eq!(server.tab_geometry_controllers[&tab_id], 1);

    let (request, _response) = scroll_request(&pane_id, 1);
    let needs_full = server.handle_client_shell_api_request(2, request);
    let request = server.app.render_dirty.take();
    assert_eq!(
        server.stream_render_request(&request.pty_sources, needs_full),
        SurfaceRenderOutcome::Full
    );
    assert_eq!(server.tab_geometry_controllers[&tab_id], 2);
    let runtime = &server.app.state.workspaces[0].test_runtimes[&pane];
    let area = small.panes[0].inner_rect;
    assert_eq!(runtime.current_size(), (area.height, area.width));
    let ServerMessage::PaneSurface(large_after) =
        read_server_message(large_render.try_recv().expect("large handover surface"))
    else {
        panic!("the large client must receive a full surface after handover");
    };
    let ServerMessage::PaneSurface(small_after) =
        read_server_message(small_render.try_recv().expect("small handover surface"))
    else {
        panic!("the small client must receive a full surface after handover");
    };
    assert_eq!(large_after.panes[0].inner_rect, large.panes[0].inner_rect);
    assert_eq!(small_after.panes[0].inner_rect, area);
    assert_ne!(small_after.frame, small.frame);
    shutdown_test_runtimes(&mut server);
}

#[tokio::test]
async fn viewport_scroll_falls_back_when_history_reveals_a_new_hyperlink() {
    const URI: &str = "https://example.com/only-in-history";
    let mut lines = format!("\x1b]8;;{URI}\x1b\\history\x1b]8;;\x1b\\\r\n").into_bytes();
    lines.extend(scrolling_lines(1..40));
    let (mut server, _control, render, pane) = viewport_test_server(&lines);
    let pane_id = server.app.public_pane_id(0, pane).expect("public pane");
    server.render_and_stream();
    let before = recv_pane_surface(&render, "live viewport");
    assert!(before.frame.hyperlinks.is_empty());

    // Start one row below the linked history, so the second request is small
    // enough to shift but cannot preserve the committed hyperlink table.
    let offset = before.panes[0].scroll.unwrap().max_offset_from_bottom - 1;
    let (request, _response) = scroll_request(&pane_id, offset);
    let needs_full = server.handle_api_request_with_shutdown_check(request);
    let dirty = server.app.render_dirty.take();
    assert_eq!(
        server.stream_render_request(&dirty.pty_sources, needs_full),
        SurfaceRenderOutcome::Retained
    );
    let _ = recv_pane_surface_patch(&render, "above live viewport");

    let (request, _response) = scroll_request(&pane_id, u64::MAX);
    let needs_full = server.handle_api_request_with_shutdown_check(request);
    assert!(!needs_full);
    let request = server.app.render_dirty.take();
    assert_eq!(
        server.stream_render_request(&request.pty_sources, needs_full),
        SurfaceRenderOutcome::Full
    );
    let ServerMessage::PaneSurface(history) =
        read_server_message(render.try_recv().expect("history surface"))
    else {
        panic!("a new hyperlink needs a full surface");
    };
    assert_eq!(history.frame.hyperlinks, [URI]);
    let metrics = history.panes[0].scroll.expect("history scroll metrics");
    assert_eq!(metrics.offset_from_bottom, metrics.max_offset_from_bottom);
    compare_retained_with_full(&mut server, 1, &history);
    shutdown_test_runtimes(&mut server);
}
