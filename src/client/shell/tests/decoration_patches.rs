use super::*;
use crate::api::schema::{PaneTextPoint, PaneTextRange};
use crate::protocol::render_ansi::BlitEncoder;
use crate::protocol::{PaneSurfacePatch, PaneSurfacePatchRow, PaneSurfaceScrollMetrics};

const SIZE: (u16, u16) = (106, 20);

fn shell(snapshot: &ClientShellSnapshot) -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.config.copy_on_select = false;
    state.config.tab_bar_position = TabBarPositionConfig::Bottom;
    state.set_snapshot(Box::new(snapshot.clone()));
    let layout = state.layout(SIZE.0, SIZE.1);
    let mut surface = surface();
    let mut buffer = Buffer::empty(Rect::new(
        0,
        0,
        layout.pane_surface.width,
        layout.pane_surface.height,
    ));
    buffer.set_string(
        0,
        0,
        "a界z ",
        Style::default().add_modifier(Modifier::ITALIC),
    );
    buffer.set_string(0, 1, "abcd▐", Style::default());
    surface.frame = FrameData::from_ratatui_buffer(&buffer, surface.frame.cursor.take());
    surface.panes[0].scroll = Some(PaneSurfaceScrollMetrics {
        offset_from_bottom: 0,
        max_offset_from_bottom: 0,
        viewport_rows: 2,
    });
    surface.panes[0].rect.width = 5;
    surface.panes[0].scrollbar_rect = Some(SurfaceRect {
        x: 4,
        y: 0,
        width: 1,
        height: 2,
    });
    let mut other = surface.panes[0].clone();
    other.pane_id = "pane_2".into();
    other.focused = false;
    other.scroll = None;
    other.scrollbar_rect = None;
    other.inner_rect = SurfaceRect {
        x: 5,
        y: 0,
        width: surface.frame.width - 5,
        height: surface.frame.height,
    };
    other.rect = other.inner_rect;
    surface.panes.push(other);
    state.set_pane_surface(surface);
    state
}

struct Script {
    patch: ClientShellState,
    full: ClientShellState,
    presented: FrameData,
}

impl Script {
    fn new() -> Self {
        Self::with_snapshot(&snapshot())
    }

    fn with_snapshot(snapshot: &ClientShellSnapshot) -> Self {
        let (mut patch, mut full) = (shell(snapshot), shell(snapshot));
        let presented = patch.compose(SIZE.0, SIZE.1).unwrap().frame;
        assert_eq!(presented, full.compose(SIZE.0, SIZE.1).unwrap().frame);
        Self {
            patch,
            full,
            presented,
        }
    }

    fn check(&mut self, patch: ClientComposedSurfacePatch) -> usize {
        let changed = patch.rows.iter().map(|row| row.cells.len()).sum();
        self.presented = apply_composed_surface_patch(&self.presented, patch).unwrap();
        assert_eq!(
            self.presented,
            self.full.compose(SIZE.0, SIZE.1).unwrap().frame
        );
        changed
    }

    fn check_decoration_patch(&mut self) -> usize {
        let patch = self
            .patch
            .decoration_patch(SIZE.0, SIZE.1)
            .expect("decoration patch, not a recomposition");
        self.check(patch)
    }

    fn mouse(&mut self, kind: MouseEventKind, x: u16, y: u16, repaint: bool) -> usize {
        for state in [&mut self.patch, &mut self.full] {
            let rect = state.hits.panes[0].inner_rect;
            // Make drag coalescing deterministic without sleeping.
            state.last_composed_at = None;
            let input = RawInputEvent::Mouse(MouseEvent {
                kind,
                column: rect.x + x,
                row: rect.y + y,
                modifiers: KeyModifiers::empty(),
            });
            let outcome = state.handle_raw_events(vec![input]);
            if repaint {
                assert!(outcome.repaint && outcome.decoration_only);
            }
        }
        if repaint {
            self.check_decoration_patch()
        } else {
            0
        }
    }

    fn key(&mut self, key: KeyCode) -> usize {
        for state in [&mut self.patch, &mut self.full] {
            let result = state.handle_raw_events(vec![RawInputEvent::Key(
                crate::input::TerminalKey::new(key, KeyModifiers::empty()),
            )]);
            assert!(result.repaint && result.decoration_only);
        }
        self.check_decoration_patch()
    }

    fn apply_output(&mut self, pane: usize, x: u16, y: u16, symbol: &str) -> usize {
        let source = self.patch.pane_surface.as_ref().unwrap();
        let mut next = source.clone();
        next.surface_revision += 1;
        next.panes[pane].content_revision += 2;
        let index = usize::from(y) * usize::from(source.frame.width) + usize::from(x);
        next.frame.cells[index].symbol = symbol.into();
        let update = PaneSurfacePatch {
            boot_id: next.boot_id.clone(),
            projection_revision: next.projection_revision,
            base_surface_revision: source.surface_revision,
            surface_revision: next.surface_revision,
            panes: vec![next.panes[pane].clone()],
            rows: vec![PaneSurfacePatchRow {
                x,
                y,
                cells: vec![next.frame.cells[index].clone()],
            }],
            cursor: next.frame.cursor.clone(),
        };
        self.full.set_pane_surface(next);
        let ClientPaneSurfacePatchOutcome::Applied(Some(patch)) =
            self.patch.apply_pane_surface_patch(update)
        else {
            panic!("output patch, not a recomposition");
        };
        self.check(patch)
    }
}

const OVERLAY_SIZE: (u16, u16) = (200, 60);

fn overlay_shell() -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut snapshot = snapshot();
    let pane = snapshot.panes[0].clone();
    snapshot.panes.clear();
    for n in 1..=200 {
        let mut pane = pane.clone();
        pane.pane_id = format!("pane_{n}");
        pane.label = Some(format!("한글 작업 {n:03}"));
        pane.focused = n == 1;
        snapshot.panes.push(pane);
    }
    snapshot.agents.push(ClientShellAgent {
        pane_id: "pane_2".into(),
        workspace_id: "ws_1".into(),
        tab_id: "tab_1".into(),
        name: Some("한글 차단".into()),
        display_agent: None,
        agent: Some("pi".into()),
        title: None,
        terminal_title: None,
        terminal_title_stripped: None,
        agent_status: AgentStatus::Blocked,
        state_change_seq: 1,
        state_labels: Vec::new(),
        tokens: Vec::new(),
        focused: false,
    });
    let mut surface = surface();
    let template = surface.panes[0].clone();
    state.set_snapshot(Box::new(snapshot));
    let area = state.layout(OVERLAY_SIZE.0, OVERLAY_SIZE.1).pane_surface;
    let mut buffer = Buffer::empty(Rect::new(0, 0, area.width, area.height));
    for y in 0..area.height {
        buffer.set_string(
            0,
            y,
            "한글·pane ".repeat(usize::from(area.width) / 10),
            Style::default().add_modifier(Modifier::ITALIC),
        );
    }
    let w = area.width / 20;
    let h = area.height / 10;
    surface.panes = (0..200)
        .map(|n| {
            let mut pane = template.clone();
            pane.pane_id = format!("pane_{}", n + 1);
            pane.focused = n == 0;
            pane.rect = SurfaceRect {
                x: n % 20 * w,
                y: n / 20 * h,
                width: w,
                height: h,
            };
            pane.inner_rect = pane.rect;
            pane
        })
        .collect();
    surface.frame = FrameData::from_ratatui_buffer(&buffer, surface.frame.cursor.take());
    state.set_pane_surface(surface);
    state
}

struct OverlayScript {
    patch: ClientShellState,
    full: ClientShellState,
    presented: BlitEncoder,
    size: (u16, u16),
}

impl OverlayScript {
    fn new() -> Self {
        Self {
            patch: overlay_shell(),
            full: overlay_shell(),
            presented: BlitEncoder::new(),
            size: OVERLAY_SIZE,
        }
    }

    fn assert_hits(&self) {
        let (a, b) = (&self.patch.hits, &self.full.hits);
        assert_eq!(a.navigator_popup, b.navigator_popup);
        assert_eq!(a.navigator_search, b.navigator_search);
        assert_eq!(a.navigator_rows, b.navigator_rows);
        assert_eq!(a.navigator_scrollbar, b.navigator_scrollbar);
        assert_eq!(a.navigator_scroll_metrics, b.navigator_scroll_metrics);
        assert_eq!(a.overlay_primary, b.overlay_primary);
        assert_eq!(a.overlay_clear, b.overlay_clear);
        assert_eq!(a.overlay_cancel, b.overlay_cancel);
        assert_eq!(a.global_menu_rows, b.global_menu_rows);
        assert_eq!(a.context_menu_rows, b.context_menu_rows);
        assert_eq!(a.settings_popup, b.settings_popup);
        assert_eq!(a.settings_tabs, b.settings_tabs);
        assert_eq!(a.settings_choices, b.settings_choices);
        assert_eq!(a.help_scrollbar, b.help_scrollbar);
        assert_eq!(a.help_scroll_metrics, b.help_scroll_metrics);
        assert_eq!(a.panes.len(), b.panes.len());
    }

    fn full(&mut self) {
        let (cols, rows) = self.size;
        let patch = self.patch.compose(cols, rows).unwrap();
        let full = self.full.compose(cols, rows).unwrap();
        assert_eq!(patch.frame, full.frame);
        let encoded = self.presented.encode(&full.frame, false);
        self.presented.commit(full.frame, encoded);
        self.assert_hits();
    }

    fn input(&mut self, input: impl Fn() -> RawInputEvent) -> ClientShellInput {
        let a = self.patch.handle_raw_events(vec![input()]);
        let b = self.full.handle_raw_events(vec![input()]);
        assert!(a.repaint && b.repaint);
        a
    }

    fn key(&mut self, key: KeyCode, modifiers: KeyModifiers) -> ClientShellInput {
        self.input(|| RawInputEvent::Key(crate::input::TerminalKey::new(key, modifiers)))
    }

    fn check_patch(&mut self, outcome: ClientShellInput) -> FrameData {
        assert!(
            outcome.overlay_only,
            "input was not routed to the overlay patch"
        );
        let (cols, rows) = self.size;
        let patch = self.patch.overlay_patch(cols, rows).expect("overlay patch");
        let full = self.full.compose(cols, rows).unwrap();
        let encoded = self
            .presented
            .encode_patch(&patch.rows, patch.cursor.clone(), false)
            .unwrap();
        if !encoded.bytes.is_empty() {
            assert_eq!(
                encoded.bytes,
                self.presented.encode(&full.frame, false).bytes
            );
        }
        assert!(self
            .presented
            .commit_patch(&patch.rows, patch.cursor, encoded));
        assert!(self.presented.is_current(&full.frame));
        self.assert_hits();
        full.frame
    }
}

fn working_agent_snapshot() -> ClientShellSnapshot {
    let mut model = snapshot();
    model.agents.push(ClientShellAgent {
        pane_id: "pane_1".into(),
        workspace_id: "ws_1".into(),
        tab_id: "tab_1".into(),
        name: Some("worker".into()),
        display_agent: None,
        agent: Some("pi".into()),
        title: Some("reading 界".into()),
        terminal_title: None,
        terminal_title_stripped: None,
        agent_status: AgentStatus::Working,
        state_change_seq: 1,
        state_labels: Vec::new(),
        tokens: Vec::new(),
        focused: true,
    });
    model
}

#[test]
fn retained_metadata_decode_and_presentation_match_full_grid_across_mixed_updates() {
    use crate::protocol::{surface_delta, surface_reuse, ServerMessage};

    let mut model = working_agent_snapshot();
    let mut script = Script::with_snapshot(&model);
    let mut base = script.patch.pane_surface.clone().unwrap();
    let mut legacy = surface_reuse::Decoder::new(true, false);
    let mut retained = surface_reuse::Decoder::new(true, false);
    let seed = ServerMessage::PaneSurface(base.clone());
    legacy.decode(seed.clone()).unwrap();
    retained.decode_retaining_grid(seed).unwrap();
    let mut random = 0x51ab09d3_u32;
    let mut compact_count = 0;
    let mut saw_rows = false;
    for step in 1..=48_u64 {
        random = random.wrapping_mul(1664525).wrapping_add(1013904223);
        let kind = (random >> 16) % 3;
        model.revision += 1;
        model.agents[0].agent_status = if step % 2 == 0 {
            AgentStatus::Blocked
        } else {
            AgentStatus::Working
        };
        model.agents[0].state_change_seq += 1;
        let mut next = base.clone();
        next.surface_revision += 1;
        next.projection_revision = model.revision;
        if kind != 0 {
            let cell = 7 + (random as usize % (next.frame.cells.len() - 7));
            next.frame.cells[cell].symbol = if step % 2 == 0 { "X" } else { "Y" }.into();
        }
        let wire = match kind {
            0 => {
                let mut header = next.clone();
                header.frame.cells.clear();
                surface_delta::message_reusing_grid(&base, &mut header, false)
                    .unwrap()
                    .unwrap()
            }
            1 => surface_delta::message(&base, &mut ServerMessage::PaneSurface(next.clone()))
                .unwrap()
                .unwrap(),
            _ => ServerMessage::PaneSurface(next.clone()),
        };
        let ServerMessage::PaneSurface(full) = legacy.decode(wire.clone()).unwrap() else {
            panic!("full grid");
        };
        let decoded = retained.decode_retaining_grid(wire.clone()).unwrap();
        let ServerMessage::PaneSurface(decoded_surface) = decoded.message else {
            panic!("retained surface");
        };
        assert_eq!(full, next);
        for state in [&mut script.patch, &mut script.full] {
            state.set_snapshot(Box::new(model.clone()));
        }
        script.full.set_pane_surface(full);
        if let Some(grid) = decoded.retained_grid {
            compact_count += 1;
            assert!(decoded_surface.frame.cells.is_empty());
            let mut expanded = decoded_surface.clone();
            grid.clone().expand(&mut expanded);
            assert_eq!(expanded, next);
            assert!(legacy.decode(wire.clone()).is_err());
            assert!(
                retained.decode_retaining_grid(wire).is_err(),
                "a retained delta cannot advance the baseline twice"
            );
            let old_cells = script
                .patch
                .pane_surface
                .as_ref()
                .unwrap()
                .frame
                .cells
                .as_ptr();
            let mut header = Some(decoded_surface);
            let patch = script
                .patch
                .install_retained_metadata_surface(&mut header, &grid, SIZE.0, SIZE.1)
                .expect("retained baseline accepted")
                .expect("sidebar patch");
            assert!(header.is_none());
            assert_eq!(
                script
                    .patch
                    .pane_surface
                    .as_ref()
                    .unwrap()
                    .frame
                    .cells
                    .as_ptr(),
                old_cells
            );
            let pane = script.patch.layout(SIZE.0, SIZE.1).pane_surface;
            assert!(patch
                .rows
                .iter()
                .all(|row| row.x < pane.x || row.y >= pane.bottom()));
            saw_rows |= script.check(patch) != 0;
        } else {
            assert_eq!(decoded_surface, next);
            script.patch.set_pane_surface(decoded_surface);
            script.presented = script.patch.compose(SIZE.0, SIZE.1).unwrap().frame;
            assert_eq!(
                script.presented,
                script.full.compose(SIZE.0, SIZE.1).unwrap().frame
            );
        }
        assert_eq!(script.patch.pane_surface, script.full.pane_surface);
        base = next;
    }
    assert!(compact_count > 8 && saw_rows);
}

#[test]
fn retained_metadata_completion_matches_acknowledged_full_chrome() {
    use crate::protocol::{surface_delta, surface_reuse, ServerMessage};

    let mut model = working_agent_snapshot();
    let mut script = Script::with_snapshot(&model);
    assert!(!script.patch.hits.agents.is_empty());

    model.revision += 1;
    model.agents[0].agent_status = AgentStatus::Idle;
    model.agents[0].state_change_seq += 1;
    for state in [&mut script.patch, &mut script.full] {
        state.set_snapshot(Box::new(model.clone()));
        assert_eq!(
            state.snapshot.as_ref().unwrap().agents[0].agent_status,
            AgentStatus::Done
        );
    }
    assert!(script
        .patch
        .compose_after_snapshot(SIZE.0, SIZE.1)
        .is_none());

    let base = script.patch.pane_surface.clone().unwrap();
    let mut next = base.clone();
    next.projection_revision = model.revision;
    next.surface_revision += 1;
    script.full.set_pane_surface(next.clone());

    let mut decoder = surface_reuse::Decoder::new(true, false);
    decoder
        .decode_retaining_grid(ServerMessage::PaneSurface(base.clone()))
        .unwrap();
    next.frame.cells.clear();
    let wire = surface_delta::message_reusing_grid(&base, &mut next, false)
        .unwrap()
        .unwrap();
    let decoded = decoder.decode_retaining_grid(wire).unwrap();
    let ServerMessage::PaneSurface(header) = decoded.message else {
        panic!("expected a retained surface");
    };
    let patch = script
        .patch
        .install_retained_metadata_surface(
            &mut Some(header),
            &decoded.retained_grid.unwrap(),
            SIZE.0,
            SIZE.1,
        )
        .flatten()
        .expect("header-only surface should patch the chrome");
    assert!(script.check(patch) > 0);
    assert_eq!(
        script.patch.snapshot.as_ref().unwrap().agents[0].agent_status,
        AgentStatus::Idle
    );
}

#[test]
fn host_palette_repaint_between_snapshot_and_surface_matches_full_compose() {
    let mut script = Script::new();
    let mut model = snapshot();
    model.revision += 1;
    model.workspaces[0].branch = Some("topic".into());
    for state in [&mut script.patch, &mut script.full] {
        state.config.theme_runtime.auto_switch = true;
        state.set_snapshot(Box::new(model.clone()));
    }
    assert!(script
        .patch
        .compose_after_snapshot(SIZE.0, SIZE.1)
        .is_none());

    for state in [&mut script.patch, &mut script.full] {
        let repaint = state.handle_raw_events(vec![RawInputEvent::HostColorSchemeChanged(
            crate::terminal_theme::HostAppearance::Light,
        )]);
        assert!(repaint.repaint && !repaint.decoration_only);
    }
    // An independent full redraw cannot present before the matching surface.
    assert!(script.patch.compose(SIZE.0, SIZE.1).is_none());

    let mut next = script.patch.pane_surface.clone().unwrap();
    next.projection_revision = model.revision;
    next.surface_revision += 1;
    script.full.set_pane_surface(next.clone());
    assert!(script
        .patch
        .install_surface_with_chrome_patch(next, SIZE.0, SIZE.1)
        .is_none());
    let actual = script.patch.compose(SIZE.0, SIZE.1).unwrap().frame;
    assert_eq!(actual, script.full.compose(SIZE.0, SIZE.1).unwrap().frame);
}

#[test]
fn consecutive_metadata_snapshots_preserve_all_chrome_changes() {
    let mut script = Script::new();
    let mut model = snapshot();
    model.revision += 1;
    model.workspaces[0].label = "renamed workspace".into();
    script.patch.set_snapshot(Box::new(model.clone()));
    assert!(script
        .patch
        .compose_after_snapshot(SIZE.0, SIZE.1)
        .is_none());

    model.revision += 1;
    model.tabs[0].label = "renamed tab".into();
    script.patch.set_snapshot(Box::new(model.clone()));
    script.full.set_snapshot(Box::new(model.clone()));
    assert!(script
        .patch
        .compose_after_snapshot(SIZE.0, SIZE.1)
        .is_none());

    let mut next = script.patch.pane_surface.clone().unwrap();
    next.projection_revision = model.revision;
    next.surface_revision += 1;
    script.full.set_pane_surface(next.clone());
    assert!(script
        .patch
        .install_surface_with_chrome_patch(next, SIZE.0, SIZE.1)
        .is_none());
    assert_eq!(
        script.patch.compose(SIZE.0, SIZE.1).unwrap().frame,
        script.full.compose(SIZE.0, SIZE.1).unwrap().frame
    );
}

#[test]
fn metadata_snapshot_patches_match_full_compose_without_repainting_terminal() {
    let mut script = Script::new();
    let mut next = snapshot();
    next.revision += 1;
    next.workspaces[0].label = "workspace 界".into();
    next.tabs[0].label = "tab 界".into();
    next.tabs[0].custom_label = true;
    next.agents.push(ClientShellAgent {
        pane_id: "pane_1".into(),
        workspace_id: "ws_1".into(),
        tab_id: "tab_1".into(),
        name: Some("worker".into()),
        display_agent: None,
        agent: Some("pi".into()),
        title: Some("reading 界".into()),
        terminal_title: None,
        terminal_title_stripped: None,
        agent_status: AgentStatus::Working,
        state_change_seq: 2,
        state_labels: Vec::new(),
        tokens: Vec::new(),
        focused: true,
    });
    let mut next_surface = script.patch.pane_surface.clone().unwrap();
    next_surface.projection_revision = next.revision;
    next_surface.surface_revision += 1;
    // A server-rendered title can change in the same replacement.
    next_surface.frame.cells[0].symbol = "T".into();
    script.patch.set_snapshot(Box::new(next.clone()));
    script.full.set_snapshot(Box::new(next));
    assert!(script
        .patch
        .compose_after_snapshot(SIZE.0, SIZE.1)
        .is_none());
    assert!(script.patch.hits.panes.is_empty());
    let patch = script
        .patch
        .install_surface_with_chrome_patch(next_surface.clone(), SIZE.0, SIZE.1)
        .expect("coherent metadata successor should patch the retained screen");
    script.full.set_pane_surface(next_surface);
    let pane_x = script.patch.layout(SIZE.0, SIZE.1).pane_surface.x;
    assert_eq!(
        patch
            .rows
            .iter()
            .filter(|row| row.y == 0 && row.x >= pane_x)
            .map(|row| row.cells.len())
            .sum::<usize>(),
        1
    );
    assert!(script.check(patch) > 1);
    assert_eq!(script.patch.hits.tabs, script.full.hits.tabs);
    assert_eq!(script.patch.hits.agents, script.full.hits.agents);
    assert_eq!(script.patch.hits.panes.len(), script.full.hits.panes.len());

    let mut structural = script.patch.snapshot.clone().unwrap();
    structural.revision += 1;
    structural.panes.clear();
    script.patch.set_snapshot(structural);
    assert!(script.patch.pending_metadata_patch.is_none());
}

#[test]
fn tab_switch_patch_matches_full_compose_and_replaces_hit_targets() {
    let mut script = Script::new();
    let mut old = snapshot();
    let mut other_tab = old.tabs[0].clone();
    other_tab.tab_id = "tab_2".into();
    other_tab.label = "second".into();
    other_tab.number = 2;
    other_tab.focused = false;
    old.tabs.push(other_tab);
    let mut other_pane = old.panes[0].clone();
    other_pane.pane_id = "pane_other".into();
    other_pane.tab_id = "tab_2".into();
    other_pane.focused = false;
    old.panes.push(other_pane);
    for state in [&mut script.patch, &mut script.full] {
        state.set_snapshot(Box::new(old.clone()));
    }
    script.presented = script.patch.compose(SIZE.0, SIZE.1).unwrap().frame;
    assert_eq!(
        script.presented,
        script.full.compose(SIZE.0, SIZE.1).unwrap().frame
    );

    let mut next = old;
    next.revision += 1;
    next.focused_tab_id = Some("tab_2".into());
    next.focused_pane_id = Some("pane_other".into());
    next.workspaces[0].active_tab_id = "tab_2".into();
    next.tabs[0].focused = false;
    next.tabs[1].focused = true;
    next.panes[0].focused = false;
    next.panes[1].focused = true;
    let mut next_surface = script.patch.pane_surface.clone().unwrap();
    next_surface.projection_revision = next.revision;
    next_surface.surface_revision += 1;
    next_surface.panes.truncate(1);
    next_surface.panes[0].pane_id = "pane_other".into();
    next_surface.splits = vec![crate::protocol::PaneSurfaceSplit {
        direction: crate::protocol::PaneSurfaceSplitDirection::Horizontal,
        pos: 6,
        path: Vec::new(),
        area: SurfaceRect {
            x: 0,
            y: 0,
            width: 12,
            height: 4,
        },
        hit_rect: SurfaceRect {
            x: 6,
            y: 0,
            width: 1,
            height: 4,
        },
    }];
    next_surface.frame.cells[1].symbol = "b".into();
    script.patch.set_snapshot(Box::new(next.clone()));
    script.full.set_snapshot(Box::new(next));
    let patch = script
        .patch
        .install_surface_with_chrome_patch(next_surface.clone(), SIZE.0, SIZE.1)
        .expect("simple tab switch should use a cell patch");
    script.full.set_pane_surface(next_surface);
    let area = script.patch.layout(SIZE.0, SIZE.1).pane_surface;
    assert_eq!(
        patch
            .rows
            .iter()
            .find(|row| row.x == area.x + 1 && row.y == area.y)
            .map(|row| row.cells.len()),
        Some(2),
        "the old wide glyph's tail must be repainted",
    );
    script.check(patch);
    assert_eq!(script.patch.hits.panes.len(), 1);
    assert_eq!(script.patch.hits.panes[0].pane_id, "pane_other");
    assert_eq!(
        script.patch.hits.pane_splits[0].hit_rect,
        script.full.hits.pane_splits[0].hit_rect
    );
    assert_eq!(script.patch.hits.tabs, script.full.hits.tabs);
}

#[test]
fn navigator_input_patches_match_full_compose_with_two_hundred_panes() {
    let mut script = OverlayScript::new();
    script.full();
    for state in [&mut script.patch, &mut script.full] {
        state.open_navigator_overlay();
        assert!(state
            .overlay_patch(OVERLAY_SIZE.0, OVERLAY_SIZE.1)
            .is_none());
    }
    script.full();
    assert!(
        script
            .patch
            .hits
            .navigator_scroll_metrics
            .unwrap()
            .max_offset_from_bottom
            > 100
    );
    let search = script.patch.hits.navigator_search;
    let outcome = script.input(|| {
        RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: search.x,
            row: search.y,
            modifiers: KeyModifiers::NONE,
        })
    });
    script.check_patch(outcome);
    for (code, modifiers) in [
        (KeyCode::Down, KeyModifiers::NONE),
        (KeyCode::Up, KeyModifiers::NONE),
        (KeyCode::Char('d'), KeyModifiers::CONTROL),
        (KeyCode::Char('u'), KeyModifiers::CONTROL),
        (KeyCode::End, KeyModifiers::NONE),
        (KeyCode::Char('b'), KeyModifiers::NONE),
        (KeyCode::Char('/'), KeyModifiers::NONE),
    ] {
        let outcome = script.key(code, modifiers);
        script.check_patch(outcome);
        assert!(
            script
                .patch
                .retained_overlay
                .as_ref()
                .unwrap()
                .cells_visited
                < usize::from(OVERLAY_SIZE.0) * usize::from(OVERLAY_SIZE.1) / 2
        );
    }
    let before = script.patch.hits.navigator_rows.len();
    let outcome =
        script.input(|| RawInputEvent::Text(crate::input::TextCommit::new("한글 작업 200")));
    script.check_patch(outcome);
    assert!(script.patch.hits.navigator_rows.len() < before);
    let outcome = script.key(KeyCode::Backspace, KeyModifiers::NONE);
    script.check_patch(outcome);
    let outcome = script.key(KeyCode::Esc, KeyModifiers::NONE);
    script.check_patch(outcome);
    let outcome = script.key(KeyCode::Esc, KeyModifiers::NONE);
    assert!(!outcome.overlay_only);
    assert!(script
        .patch
        .overlay_patch(OVERLAY_SIZE.0, OVERLAY_SIZE.1)
        .is_none());
    script.full();
    assert!(script.full.hits.navigator_rows.is_empty());
}

#[test]
fn overlay_falls_back_until_snapshot_and_surface_pair_at_the_new_size() {
    let mut script = OverlayScript::new();
    for state in [&mut script.patch, &mut script.full] {
        state.open_navigator_overlay();
    }
    script.full();
    script.size = (164, 48);
    assert!(script
        .patch
        .overlay_patch(script.size.0, script.size.1)
        .is_none());
    script.full();

    for state in [&mut script.patch, &mut script.full] {
        let mut next = state.pane_surface.clone().unwrap();
        next.projection_revision += 1;
        next.surface_revision += 1;
        state.set_pane_surface(next);
        assert!(state.overlay_patch(script.size.0, script.size.1).is_none());
        assert!(state.compose(script.size.0, script.size.1).is_none());
        let mut snapshot = state.snapshot.as_deref().unwrap().clone();
        snapshot.revision += 1;
        snapshot.panes[0].label = Some("이름 변경".into());
        state.set_snapshot(Box::new(snapshot));
        assert!(state.overlay_patch(script.size.0, script.size.1).is_none());
    }
    script.full();
    let outcome = script.key(KeyCode::Down, KeyModifiers::NONE);
    script.check_patch(outcome);
}

#[test]
fn rename_text_and_menu_selection_preserve_full_cursor_and_hit_geometry() {
    let mut script = OverlayScript::new();
    for state in [&mut script.patch, &mut script.full] {
        state.open_rename_workspace_overlay();
    }
    script.full();
    let outcome = script.input(|| RawInputEvent::Text(crate::input::TextCommit::new("서울")));
    script.check_patch(outcome);
    let outcome = script.key(KeyCode::Left, KeyModifiers::NONE);
    script.check_patch(outcome);
    let outcome = script.key(KeyCode::Delete, KeyModifiers::NONE);
    script.check_patch(outcome);

    for state in [&mut script.patch, &mut script.full] {
        state.overlay = Some(ClientShellOverlay::GlobalMenu(ClientGlobalMenuOverlay {
            highlighted: 0,
        }));
    }
    script.full();
    let outcome = script.key(KeyCode::Down, KeyModifiers::NONE);
    script.check_patch(outcome);
}

#[test]
fn output_on_an_undecorated_row_beside_a_selection_matches_full_composition() {
    let mut script = Script::new();
    script.mouse(MouseEventKind::Down(MouseButton::Left), 0, 0, false);
    assert!(script.mouse(MouseEventKind::Drag(MouseButton::Left), 3, 0, true) > 0);

    assert_eq!(script.apply_output(0, 1, 1, "e\u{301}"), 1);
}

#[test]
fn overlay_uses_full_composition_when_chrome_can_change() {
    let mut state = overlay_shell();
    state.open_navigator_overlay();
    state.compose(OVERLAY_SIZE.0, OVERLAY_SIZE.1).unwrap();
    state.config_diagnostic = Some("configuration warning".into());
    let outcome = state.handle_input_bytes(b"j");
    assert!(outcome.repaint && !outcome.overlay_only);
    assert!(state
        .overlay_patch(OVERLAY_SIZE.0, OVERLAY_SIZE.1)
        .is_none());
}

#[test]
fn navigator_edit_patches_preserve_links_inside_and_outside_the_overlay() {
    const PANE_LINK: &str = "https://example.test/pane";
    const SEARCH_LINK: &str = "https://example.test/search";

    let mut script = OverlayScript::new();
    for state in [&mut script.patch, &mut script.full] {
        state.open_navigator_overlay();
    }
    script.full();
    let left = script.patch.hits.navigator_popup.x;
    let search = script.patch.hits.navigator_search;
    let outside = (left - 1, search.y);
    let inside = (search.x + 3, search.y);
    for state in [&mut script.patch, &mut script.full] {
        let pane = state.layout(OVERLAY_SIZE.0, OVERLAY_SIZE.1).pane_surface;
        let mut surface = state.pane_surface.clone().unwrap();
        surface.frame.hyperlinks = vec![PANE_LINK.into(), SEARCH_LINK.into()];
        let index = |(x, y): (u16, u16)| {
            usize::from(y - pane.y) * usize::from(surface.frame.width) + usize::from(x - pane.x)
        };
        let edge = index(outside);
        let edit = index(inside);
        surface.frame.cells[edge - 1].symbol = " ".into();
        surface.frame.cells[edge].symbol = "界".into();
        surface.frame.cells[edge].hyperlink = Some(0);
        surface.frame.cells[edge + 1].symbol = "".into();
        surface.frame.cells[edit].symbol = "x".into();
        surface.frame.cells[edit].hyperlink = Some(1);
        state.set_pane_surface(surface);
    }
    script.full();

    let link_at = |frame: &FrameData, (x, y): (u16, u16)| {
        let index = usize::from(y) * usize::from(frame.width) + usize::from(x);
        frame.cells[index]
            .hyperlink
            .map(|id| frame.hyperlinks[id as usize].clone())
    };
    for (key, expected) in [
        (KeyCode::Char('/'), None),
        (KeyCode::Char('x'), Some(SEARCH_LINK)),
        (KeyCode::Backspace, None),
        (KeyCode::Esc, None),
    ] {
        let outcome = script.key(key, KeyModifiers::NONE);
        let frame = script.check_patch(outcome);
        assert_eq!(link_at(&frame, outside).as_deref(), Some(PANE_LINK));
        assert_eq!(link_at(&frame, inside).as_deref(), expected);
    }

    let outcome = script.key(KeyCode::Esc, KeyModifiers::NONE);
    assert!(!outcome.overlay_only);
    assert!(script
        .patch
        .overlay_patch(OVERLAY_SIZE.0, OVERLAY_SIZE.1)
        .is_none());
    let closed = script
        .full
        .compose(OVERLAY_SIZE.0, OVERLAY_SIZE.1)
        .unwrap()
        .frame;
    assert_eq!(link_at(&closed, inside).as_deref(), Some(SEARCH_LINK));
    let output = script.presented.encode(&closed, false);
    assert!(String::from_utf8_lossy(&output.bytes).contains(SEARCH_LINK));
    script.full();
}

#[test]
fn drag_patches_match_composition_across_wide_cells_and_scrollbars() {
    let mut script = Script::new();
    script.mouse(MouseEventKind::Down(MouseButton::Left), 2, 0, false);
    assert_eq!(
        script.mouse(MouseEventKind::Drag(MouseButton::Left), 3, 0, true),
        2
    );
    assert_eq!(
        script.mouse(MouseEventKind::Drag(MouseButton::Left), 1, 0, true),
        2
    );
    assert_eq!(
        script.mouse(MouseEventKind::Drag(MouseButton::Left), 1, 0, true),
        0
    );
    assert_eq!(
        script.mouse(MouseEventKind::Drag(MouseButton::Left), 8, 0, true),
        2
    );
    assert_eq!(script.apply_output(0, 1, 1, "X"), 1);
    assert_eq!(script.apply_output(0, 3, 0, "Y"), 1);
    assert_eq!(script.apply_output(1, 8, 0, "Z"), 1);
    assert_eq!(
        script.mouse(MouseEventKind::Up(MouseButton::Left), 8, 0, true),
        0
    );
}

#[test]
fn wide_glyph_replacement_repaints_a_newly_uncovered_cell() {
    let mut script = Script::new();
    script.mouse(MouseEventKind::Down(MouseButton::Left), 0, 0, false);
    script.mouse(MouseEventKind::Drag(MouseButton::Left), 2, 0, true);
    let mut next = script.patch.pane_surface.clone().unwrap();
    next.surface_revision += 1;
    next.panes[0].content_revision += 2;
    next.frame.cells[1].symbol = "i".into();
    script.full.set_pane_surface(next.clone());
    let patch = script
        .patch
        .apply_pane_surface_update(&mut next)
        .expect("wide glyph change stays on the patch path");
    let expected = script.full.compose(SIZE.0, SIZE.1).unwrap().frame;
    let mut encoder = BlitEncoder::new();
    let initial = encoder.encode(&script.presented, false);
    encoder.commit(script.presented.clone(), initial);
    let patch_bytes = encoder
        .encode_patch(&patch.rows, patch.cursor.clone(), false)
        .unwrap()
        .bytes;
    assert_eq!(patch_bytes, encoder.encode(&expected, false).bytes);
    assert_eq!(script.check(patch), 2);
}

#[test]
fn copy_cursor_search_and_other_pane_output_use_patches() {
    let mut script = Script::new();
    for state in [&mut script.patch, &mut script.full] {
        state.handle_input_bytes(b"\x02[");
    }
    script.presented = script.patch.compose(SIZE.0, SIZE.1).unwrap().frame;
    script.full.compose(SIZE.0, SIZE.1).unwrap();
    assert_eq!(script.key(KeyCode::Right), 2);
    assert_eq!(script.apply_output(1, 8, 0, "Z"), 1);
    let matches = vec![
        PaneTextRange {
            start: PaneTextPoint { row: 0, col: 0 },
            end: PaneTextPoint { row: 0, col: 1 },
        },
        PaneTextRange {
            start: PaneTextPoint { row: 0, col: 2 },
            end: PaneTextPoint { row: 0, col: 3 },
        },
    ];
    for (keys, current) in [(&b"/a\r"[..], 0), (&b"n"[..], 1)] {
        for state in [&mut script.patch, &mut script.full] {
            let outcome = state.handle_input_bytes(keys);
            let request_id = outcome
                .actions
                .iter()
                .find_map(|action| match action {
                    ClientShellAction::Endpoint { request, .. }
                        if matches!(
                            &request.method,
                            crate::api::schema::Method::PaneCopySearch(_)
                        ) =>
                    {
                        Some(request.id.as_str())
                    }
                    _ => None,
                })
                .expect("search request");
            let result = Ok(copy_search_result(matches.clone(), Some(current)));
            assert!(state.is_copy_decoration_result(request_id, &result));
            assert!(state.handle_endpoint_result("boot-1", request_id, result).0);
        }
        assert!(script.check_decoration_patch() > 0);
    }
    assert!(script.key(KeyCode::Right) <= 2);
    assert!(script.key(KeyCode::Esc) > 0);
    assert_eq!(script.apply_output(0, 0, 1, "X"), 1);
}

#[test]
fn popup_and_uncovered_main_cells_patch_without_redrawing_the_border() {
    let mut script = Script::new();
    for state in [&mut script.patch, &mut script.full] {
        let mut surface = state.pane_surface.clone().unwrap();
        surface.popup = surface_with_popup().popup;
        state.set_pane_surface(surface);
    }
    script.presented = script.patch.compose(SIZE.0, SIZE.1).unwrap().frame;
    script.full.compose(SIZE.0, SIZE.1).unwrap();
    let area = script.patch.layout(SIZE.0, SIZE.1).pane_surface;
    let hit = script.patch.hits.popup.as_ref().unwrap();
    let covered = usize::from(hit.rect.y - area.y) * usize::from(area.width)
        + usize::from(hit.rect.x - area.x);
    let input = script.patch.handle_input_bytes(b"x");
    assert!(input
        .requests
        .iter()
        .any(|request| matches!(request, ClientMessage::ClientShellPopupInput { .. })));
    let mut next = script.patch.pane_surface.clone().unwrap();
    next.surface_revision += 1;
    next.panes[1].content_revision += 2;
    next.frame.cells[covered].symbol = "H".into();
    next.frame.cells[5].symbol = "V".into();
    let popup = next.popup.as_mut().unwrap();
    popup.frame.cells[0].symbol = "x".into();
    popup.frame.cursor.as_mut().unwrap().x += 1;
    popup.mouse_reporting = true;
    popup.pixel_width += 1;
    script.full.set_pane_surface(next.clone());
    let patch = script
        .patch
        .apply_pane_surface_update(&mut next)
        .expect("popup requires only a patch");
    assert_eq!(script.check(patch), 2);
    let patched_hit = script.patch.hits.popup.as_ref().unwrap();
    let full_hit = script.full.hits.popup.as_ref().unwrap();
    assert_eq!(patched_hit.rect, full_hit.rect);
    assert_eq!(patched_hit.inner_rect, full_hit.inner_rect);
    assert_eq!(patched_hit.mouse_reporting, full_hit.mouse_reporting);
    assert_eq!(patched_hit.pixel_width, full_hit.pixel_width);
}
