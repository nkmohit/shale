//! Geometry, bounds containment, overflow, and intact-cell regression checks for
//! compact viewports (`900x600`, `1024x700`, `680x420`) and `140%` UI font scale,
//! paired with wide-viewport controls (`1440x900`, `900x650`).

use super::layout_audit::*;
use super::*;

fn mount_sized(
    cx: &mut TestAppContext,
    w: f32,
    h: f32,
    state: shale_ui::ShaleUiState,
) -> (
    WindowHandle<Root>,
    Entity<ShaleRootView>,
    Arc<Mutex<Vec<AppCommand>>>,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let captured: Arc<Mutex<Vec<AppCommand>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let cb: CommandCallback = Arc::new(move |cmd| {
        if let Ok(mut guard) = sink.lock() {
            guard.push(cmd);
        }
    });
    let mut content = None;
    let handle = cx.open_window(size(px(w), px(h)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, cb, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    (handle, content.expect("root view mounted"), captured)
}

fn mount_standalone_quick_ask(
    cx: &mut TestAppContext,
    w: f32,
    h: f32,
    state: shale_ui::ShaleUiState,
) -> (
    WindowHandle<Root>,
    Entity<ShaleRootView>,
    Arc<Mutex<Vec<AppCommand>>>,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let captured: Arc<Mutex<Vec<AppCommand>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let cb: CommandCallback = Arc::new(move |cmd| {
        if let Ok(mut guard) = sink.lock() {
            guard.push(cmd);
        }
    });
    let mut content = None;
    let handle = cx.open_window(size(px(w), px(h)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::quick_ask_window(state, cb, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    (
        handle,
        content.expect("standalone quick ask mounted"),
        captured,
    )
}

fn showcase_state(scale: f32) -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.ui_font_scale = scale;
    state.sidebar_collapsed = false;
    state
}

fn long_response_quick_ask_state(scale: f32) -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.ui_font_scale = scale;
    state.quick_ask.prompt = "Explain SQLite WAL checkpoint trade-offs".into();
    state.quick_ask.answered_prompt = Some(state.quick_ask.prompt.clone());
    state.quick_ask.response = long_quick_ask_response();
    state.quick_ask.is_streaming = false;
    state.quick_ask.response_status = Some(MessageStatus::Complete);
    state
}

#[test]
fn layout_audit_geometry_detectors_catch_overflow_overlap_and_wrapped_cells() {
    let viewport = Rect::from_ltrb(0.0, 0.0, 900.0, 600.0);

    // Right-edge overflow (e.g., Settings Presets/Prompts buttons pushed beyond 900px)
    let clipped_right = Rect::from_ltrb(860.0, 72.0, 1012.0, 96.5);
    assert!(!clipped_right.is_contained_in(&viewport, BOUNDS_EPSILON));

    // Bottom-edge overflow (e.g., standalone Quick Ask footer pushed below 420px)
    let qa_viewport = Rect::from_ltrb(0.0, 0.0, 680.0, 420.0);
    let pushed_footer = Rect::from_ltrb(189.0, 502.5, 318.0, 520.0);
    assert!(!pushed_footer.is_contained_in(&qa_viewport, BOUNDS_EPSILON));

    // Horizontal collision on the same toolbar row (unwrapped overflow_hidden clip)
    let left_chip = Rect::from_ltrb(610.0, 558.0, 723.0, 582.0);
    let right_gauge = Rect::from_ltrb(676.0, 558.0, 772.0, 582.0);
    assert!(left_chip.collides_horizontally_on_same_row(&right_gauge, BOUNDS_EPSILON));

    // Clean two-row toolbar wrap (disjoint vertical bands) must NOT be flagged as a collision
    let wrapped_right_gauge = Rect::from_ltrb(676.0, 588.0, 772.0, 612.0);
    assert!(!left_chip.collides_horizontally_on_same_row(&wrapped_right_gauge, BOUNDS_EPSILON));

    // Multi-line table cell wrap detection (platform-independent height ratio)
    assert!(!is_wrapped_height(25.0, 25.0, SINGLE_LINE_HEIGHT_RATIO));
    assert!(is_wrapped_height(50.0, 25.0, SINGLE_LINE_HEIGHT_RATIO));
}

#[gpui_kit::test]
fn wide_control_chat_composer_and_titlebar_stay_unclipped_at_100_and_140_scale(
    cx: &mut TestAppContext,
) {
    for scale in [1.0_f32, 1.4_f32] {
        let state = showcase_state(scale);
        let (handle, view, _) = mount_sized(cx, 1440.0, 900.0, state);

        cx.update_window(handle.into(), |_, window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            window.render_frame(cx);

            let surface = format!("wide-control-chat-1440x900-{}%", (scale * 100.0) as u32);
            let mut violations = audit_titlebar(window, &surface, 1440.0, 900.0);
            violations.extend(check_within_viewport(
                window,
                &surface,
                &["shale-sidebar", "shale-thread-pane"],
                1440.0,
                900.0,
            ));
            violations.extend(audit_composer_toolbar_strict(
                window, &surface, 1440.0, 900.0, true, false,
            ));
            assert_no_violations(&violations);

            // Verify MCP and RAG controls are genuinely interactive, not just painted.
            let initial_mcp = view.read(cx).state().mcp_enabled_in_composer;
            let initial_rag = view.read(cx).state().knowledge_rag_enabled;
            window.click("composer-mcp-toggle", cx);
            window.click("composer-knowledge-toggle", cx);
            assert_ne!(view.read(cx).state().mcp_enabled_in_composer, initial_mcp);
            assert_ne!(view.read(cx).state().knowledge_rag_enabled, initial_rag);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn wide_control_settings_presets_and_prompts_stay_in_pane_at_100_and_140_scale(
    cx: &mut TestAppContext,
) {
    for scale in [1.0_f32, 1.4_f32] {
        let mut state = showcase_state(scale);
        state.mode = AppMode::Settings;
        state.settings_tab = SettingsTab::Presets;
        let (handle, view, _) = mount_sized(cx, 1440.0, 900.0, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let presets_surface =
                format!("wide-settings-presets-1440x900-{}%", (scale * 100.0) as u32);
            let preset_ids = [
                "settings-new-preset-btn",
                "settings-reset-builtin-presets-btn",
                "settings-preset-name-input",
                "settings-preset-desc-input",
                "settings-preset-icon-input",
            ];
            let mut violations = audit_titlebar(window, &presets_surface, 1440.0, 900.0);
            violations.extend(check_within_viewport(
                window,
                &presets_surface,
                &preset_ids,
                1440.0,
                900.0,
            ));
            violations.extend(check_within_container(
                window,
                &presets_surface,
                "shale-settings-view",
                &preset_ids,
            ));
            violations.extend(check_horizontal_order_no_overlap(
                window,
                &presets_surface,
                &[
                    "settings-new-preset-btn",
                    "settings-reset-builtin-presets-btn",
                ],
            ));
            assert_no_violations(&violations);

            // Switch to Prompts via live click and audit JSON import/export actions.
            window.click("settings-nav-Prompts", cx);
            assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Prompts);
            let prompts_surface =
                format!("wide-settings-prompts-1440x900-{}%", (scale * 100.0) as u32);
            let prompt_io_ids = [
                "settings-prompt-export-json-btn",
                "settings-prompt-import-merge-btn",
                "settings-prompt-import-replace-btn",
            ];
            let mut pv =
                check_within_viewport(window, &prompts_surface, &prompt_io_ids, 1440.0, 900.0);
            pv.extend(check_within_container(
                window,
                &prompts_surface,
                "settings-prompt-json-io",
                &prompt_io_ids,
            ));
            pv.extend(check_horizontal_order_no_overlap(
                window,
                &prompts_surface,
                &prompt_io_ids,
            ));
            assert_no_violations(&pv);

            // Exporting JSON populates the payload editor without clipping.
            window.click("settings-prompt-export-json-btn", cx);
            assert!(
                !view
                    .read(cx)
                    .prompt_json_io_input()
                    .read(cx)
                    .value()
                    .trim()
                    .is_empty()
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn wide_control_arena_four_columns_keep_identities_and_actions_at_100_and_140_scale(
    cx: &mut TestAppContext,
) {
    for scale in [1.0_f32, 1.4_f32] {
        let mut state = showcase_state(scale);
        state.mode = AppMode::Arena;
        let (handle, view, _) = mount_sized(cx, 1440.0, 900.0, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let surface = format!("wide-arena-4col-1440x900-{}%", (scale * 100.0) as u32);
            let model_ids = [
                "arena-col-model-0",
                "arena-col-model-1",
                "arena-col-model-2",
                "arena-col-model-3",
            ];
            let winner_ids = [
                "arena-pick-winner-0",
                "arena-pick-winner-1",
                "arena-pick-winner-2",
                "arena-pick-winner-3",
            ];
            let continue_ids = [
                "arena-continue-chat-0",
                "arena-continue-chat-1",
                "arena-continue-chat-2",
                "arena-continue-chat-3",
            ];

            let mut violations = audit_titlebar(window, &surface, 1440.0, 900.0);
            violations.extend(check_within_viewport(
                window, &surface, &model_ids, 1440.0, 900.0,
            ));
            violations.extend(check_within_viewport(
                window,
                &surface,
                &winner_ids,
                1440.0,
                900.0,
            ));
            violations.extend(check_within_viewport(
                window,
                &surface,
                &continue_ids,
                1440.0,
                900.0,
            ));
            violations.extend(check_within_container(
                window,
                &surface,
                "shale-arena-view",
                &model_ids,
            ));
            violations.extend(check_within_container(
                window,
                &surface,
                "shale-arena-view",
                &winner_ids,
            ));
            violations.extend(check_within_container(
                window,
                &surface,
                "shale-arena-view",
                &continue_ids,
            ));
            violations.extend(check_horizontal_order_no_overlap(
                window, &surface, &model_ids,
            ));
            violations.extend(check_accessible_names(window, &surface, &model_ids));
            for id in model_ids {
                violations.extend(check_min_size(window, &surface, id, 120.0, 20.0));
            }
            for (win_id, cont_id) in winner_ids.iter().zip(continue_ids.iter()) {
                violations.extend(check_horizontal_order_no_overlap(
                    window,
                    &surface,
                    &[win_id, cont_id],
                ));
            }
            assert_no_violations(&violations);

            // Winner selection stays reachable via click.
            window.click("arena-pick-winner-1", cx);
            assert_eq!(
                view.read(cx)
                    .state()
                    .arena_session
                    .as_ref()
                    .and_then(|s| s.winner),
                Some(1)
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn wide_control_standalone_quick_ask_900x650_keeps_footer_reachable_with_long_response(
    cx: &mut TestAppContext,
) {
    for scale in [1.0_f32, 1.4_f32] {
        let state = long_response_quick_ask_state(scale);
        let (handle, _view, commands) = mount_standalone_quick_ask(cx, 900.0, 650.0, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let surface = format!("wide-standalone-qa-900x650-{}%", (scale * 100.0) as u32);
            let violations = audit_quick_ask_footer(window, &surface, 900.0, 650.0);
            assert_no_violations(&violations);

            // Footer Promote action is genuinely clickable at both 100% and 140%.
            window.click("quick-ask-promote", cx);
        })
        .unwrap();

        let cmds = commands.lock().unwrap();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, AppCommand::PromoteQuickAsk { .. })),
            "expected PromoteQuickAsk after clicking quick-ask-promote at {}%",
            (scale * 100.0) as u32
        );
    }
}

#[gpui_kit::test]
fn compact_1024x700_chat_keeps_all_composer_and_titlebar_controls_unclipped_at_100_and_140_scale(
    cx: &mut TestAppContext,
) {
    for scale in [1.0_f32, 1.4_f32] {
        let state = showcase_state(scale);
        let (handle, view, _) = mount_sized(cx, 1024.0, 700.0, state);

        cx.update_window(handle.into(), |_, window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            window.render_frame(cx);

            let surface = format!("compact-chat-1024x700-{}%", (scale * 100.0) as u32);
            let mut violations = audit_titlebar(window, &surface, 1024.0, 700.0);
            violations.extend(check_within_viewport(
                window,
                &surface,
                &["shale-sidebar", "shale-thread-pane"],
                1024.0,
                700.0,
            ));
            violations.extend(audit_composer_toolbar_strict(
                window, &surface, 1024.0, 700.0, true, false,
            ));
            assert_no_violations(&violations);

            // Clicking MCP and RAG toggles works cleanly at 1024x700 even at 140% scale.
            let initial_mcp = view.read(cx).state().mcp_enabled_in_composer;
            let initial_rag = view.read(cx).state().knowledge_rag_enabled;
            window.click("composer-mcp-toggle", cx);
            window.click("composer-knowledge-toggle", cx);
            assert_ne!(view.read(cx).state().mcp_enabled_in_composer, initial_mcp);
            assert_ne!(view.read(cx).state().knowledge_rag_enabled, initial_rag);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn compact_900x600_chat_chrome_and_empty_state_stay_in_bounds_at_100_and_140_scale(
    cx: &mut TestAppContext,
) {
    for scale in [1.0_f32, 1.4_f32] {
        let state = showcase_state(scale);
        let (handle, view, _) = mount_sized(cx, 900.0, 600.0, state);

        cx.update_window(handle.into(), |_, window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            window.render_frame(cx);

            let surface = format!("compact-chat-900x600-{}%", (scale * 100.0) as u32);
            let mut violations = audit_titlebar(window, &surface, 900.0, 600.0);
            violations.extend(check_within_viewport(
                window,
                &surface,
                &["shale-sidebar", "shale-thread-pane"],
                900.0,
                600.0,
            ));
            violations.extend(audit_composer_primary_bounds(
                window, &surface, 900.0, 600.0, false,
            ));
            assert_no_violations(&violations);

            // Empty state at 900x600 keeps header above fold and composer fully inside viewport.
            view.update(cx, |v, cx| {
                v.state_mut().active_tree = None;
                cx.notify();
            });
            window.render_frame(cx);
            let empty_surface = format!("compact-empty-900x600-{}%", (scale * 100.0) as u32);
            let mut ev = audit_titlebar(window, &empty_surface, 900.0, 600.0);
            ev.extend(check_within_viewport(
                window,
                &empty_surface,
                &["shale-empty-state", "empty-state-header"],
                900.0,
                600.0,
            ));
            ev.extend(audit_composer_primary_bounds(
                window,
                &empty_surface,
                900.0,
                600.0,
                false,
            ));
            assert_no_violations(&ev);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn benchmark_10k_keeps_short_table_cells_intact_and_compact_chip_visible_at_wide_and_900x600(
    cx: &mut TestAppContext,
) {
    for (w, h, strict_toolbar) in [(1440.0_f32, 900.0_f32, true), (900.0_f32, 600.0_f32, false)] {
        let mut state = benchmark_10k_state();
        state.ui_font_scale = 1.0;
        state.sidebar_collapsed = false;
        let (handle, view, _) = mount_sized(cx, w, h, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            window.render_frame(cx);

            let surface = format!("bench10k-{w:.0}x{h:.0}-100%");
            let mut violations = audit_titlebar(window, &surface, w, h);
            if strict_toolbar {
                violations.extend(audit_composer_toolbar_strict(
                    window, &surface, w, h, false, true,
                ));
            } else {
                violations.extend(audit_composer_primary_bounds(window, &surface, w, h, true));
            }
            violations.extend(check_short_table_cells_intact(
                window,
                &surface,
                "Metric",
                BENCH10K_SHORT_TABLE_CELLS,
                SINGLE_LINE_HEIGHT_RATIO,
            ));
            assert_no_violations(&violations);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn compact_arena_keeps_actions_and_model_headers_usable_across_compact_viewports(
    cx: &mut TestAppContext,
) {
    for (w, h, scale, min_header_w) in [
        (1024.0_f32, 700.0_f32, 1.0_f32, 90.0_f32),
        (1024.0, 700.0, 1.4, 90.0),
        (900.0, 600.0, 1.0, 72.0),
        (900.0, 600.0, 1.4, 0.0),
    ] {
        let mut state = showcase_state(scale);
        state.mode = AppMode::Arena;
        let (handle, view, _) = mount_sized(cx, w, h, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let surface = format!("compact-arena-{w:.0}x{h:.0}-{}%", (scale * 100.0) as u32);
            let model_ids = [
                "arena-col-model-0",
                "arena-col-model-1",
                "arena-col-model-2",
                "arena-col-model-3",
            ];
            let winner_ids = [
                "arena-pick-winner-0",
                "arena-pick-winner-1",
                "arena-pick-winner-2",
                "arena-pick-winner-3",
            ];
            let continue_ids = [
                "arena-continue-chat-0",
                "arena-continue-chat-1",
                "arena-continue-chat-2",
                "arena-continue-chat-3",
            ];

            let mut violations = audit_titlebar(window, &surface, w, h);
            violations.extend(check_within_viewport(window, &surface, &model_ids, w, h));
            violations.extend(check_within_viewport(window, &surface, &winner_ids, w, h));
            violations.extend(check_within_viewport(window, &surface, &continue_ids, w, h));
            violations.extend(check_horizontal_order_no_overlap(
                window, &surface, &model_ids,
            ));
            violations.extend(check_accessible_names(window, &surface, &model_ids));
            if min_header_w > 0.0 {
                for id in model_ids {
                    violations.extend(check_min_size(window, &surface, id, min_header_w, 20.0));
                }
            }
            for (win_id, cont_id) in winner_ids.iter().zip(continue_ids.iter()) {
                violations.extend(check_horizontal_order_no_overlap(
                    window,
                    &surface,
                    &[win_id, cont_id],
                ));
            }
            assert_no_violations(&violations);

            // Winner selection remains reachable at compact sizes.
            window.click("arena-pick-winner-2", cx);
            assert_eq!(
                view.read(cx)
                    .state()
                    .arena_session
                    .as_ref()
                    .and_then(|s| s.winner),
                Some(2)
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn compact_settings_navigation_and_prompts_stay_reachable_at_1024x700_and_900x600(
    cx: &mut TestAppContext,
) {
    for (w, h) in [(1024.0_f32, 700.0_f32), (900.0, 600.0)] {
        for scale in [1.0_f32, 1.4_f32] {
            let mut state = showcase_state(scale);
            state.mode = AppMode::Settings;
            state.settings_tab = SettingsTab::Prompts;
            let (handle, view, _) = mount_sized(cx, w, h, state);

            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                let surface = format!("compact-settings-{w:.0}x{h:.0}-{}%", (scale * 100.0) as u32);
                let nav_ids = [
                    "settings-nav-General",
                    "settings-nav-Providers",
                    "settings-nav-Appearance",
                    "settings-nav-Presets",
                    "settings-nav-Prompts",
                    "settings-nav-Usage & Cost",
                ];
                let mut violations = audit_titlebar(window, &surface, w, h);
                violations.extend(check_within_viewport(window, &surface, &nav_ids, w, h));
                violations.extend(check_within_container(
                    window,
                    &surface,
                    "shale-settings-view",
                    &nav_ids,
                ));

                // At 1024x700 @ 100%, Prompts JSON I/O controls must stay strictly inside their card.
                if (w - 1024.0).abs() < 1.0 && (scale - 1.0).abs() < 0.01 {
                    let prompt_io_ids = [
                        "settings-prompt-export-json-btn",
                        "settings-prompt-import-merge-btn",
                        "settings-prompt-import-replace-btn",
                    ];
                    violations.extend(check_within_viewport(
                        window,
                        &surface,
                        &prompt_io_ids,
                        w,
                        h,
                    ));
                    violations.extend(check_within_container(
                        window,
                        &surface,
                        "settings-prompt-json-io",
                        &prompt_io_ids,
                    ));
                    violations.extend(check_horizontal_order_no_overlap(
                        window,
                        &surface,
                        &prompt_io_ids,
                    ));
                }
                assert_no_violations(&violations);

                // Verify switching tabs via compact Settings nav remains interactive.
                window.click("settings-nav-Appearance", cx);
                assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Appearance);
                assert!(window.try_find("settings-appearance-view").is_some());
            })
            .unwrap();
        }
    }
}

#[gpui_kit::test]
fn compact_680x420_standalone_quick_ask_keeps_footer_in_viewport_for_short_reply(
    cx: &mut TestAppContext,
) {
    for scale in [1.0_f32, 1.4_f32] {
        let mut state = showcase_state(scale);
        state.quick_ask.prompt = "Summarize WAL mode".into();
        state.quick_ask.answered_prompt = Some(state.quick_ask.prompt.clone());
        state.quick_ask.response =
            "WAL appends committed pages sequentially so concurrent readers never block writers."
                .into();
        state.quick_ask.is_streaming = false;
        state.quick_ask.response_status = Some(MessageStatus::Complete);

        let (handle, _view, commands) = mount_standalone_quick_ask(cx, 680.0, 420.0, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let surface = format!("compact-standalone-qa-680x420-{}%", (scale * 100.0) as u32);
            let violations = audit_quick_ask_footer(window, &surface, 680.0, 420.0);
            assert_no_violations(&violations);

            window.click("quick-ask-promote", cx);
        })
        .unwrap();

        let cmds = commands.lock().unwrap();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, AppCommand::PromoteQuickAsk { .. })),
            "expected PromoteQuickAsk from compact Quick Ask footer at {}%",
            (scale * 100.0) as u32
        );
    }
}

// ---------------------------------------------------------------------------
// Strict regression gates tracking open layout issues (#350, #352, #353, #354, #356).
// Remove `#[ignore]` as each upstream fix lands on `main`.
// ---------------------------------------------------------------------------

#[gpui_kit::test]
#[ignore = "tracks #350: long standalone Quick Ask response currently pushes footer past 680x420 on main"]
fn issue_350_standalone_quick_ask_680x420_long_response_keeps_footer_in_viewport(
    cx: &mut TestAppContext,
) {
    for scale in [1.0_f32, 1.4_f32] {
        let state = long_response_quick_ask_state(scale);
        let (handle, _view, _) = mount_standalone_quick_ask(cx, 680.0, 420.0, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let surface = format!("issue-350-qa-680x420-{}%", (scale * 100.0) as u32);
            let violations = audit_quick_ask_footer(window, &surface, 680.0, 420.0);
            assert_no_violations(&violations);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
#[ignore = "tracks #352: composer toolbar left/right clusters currently collide at 900x600 on main"]
fn issue_352_compact_900x600_composer_toolbar_keeps_mcp_and_rag_unclipped(cx: &mut TestAppContext) {
    for scale in [1.0_f32, 1.4_f32] {
        let state = showcase_state(scale);
        let (handle, view, _) = mount_sized(cx, 900.0, 600.0, state);

        cx.update_window(handle.into(), |_, window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            let surface = format!("issue-352-showcase-900x600-{}%", (scale * 100.0) as u32);
            let violations =
                audit_composer_toolbar_strict(window, &surface, 900.0, 600.0, true, false);
            assert_no_violations(&violations);
        })
        .unwrap();

        let mut bench = benchmark_10k_state();
        bench.ui_font_scale = scale;
        bench.sidebar_collapsed = false;
        let (b_handle, b_view, _) = mount_sized(cx, 900.0, 600.0, bench);
        cx.update_window(b_handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let scroller = b_view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            let surface = format!("issue-352-bench10k-900x600-{}%", (scale * 100.0) as u32);
            let violations =
                audit_composer_toolbar_strict(window, &surface, 900.0, 600.0, false, true);
            assert_no_violations(&violations);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
#[ignore = "tracks #353: Settings Presets and Prompts actions currently overflow pane bounds at 900x600 on main"]
fn issue_353_settings_presets_and_prompts_stay_within_pane_at_900x600(cx: &mut TestAppContext) {
    for scale in [1.0_f32, 1.4_f32] {
        let mut state = showcase_state(scale);
        state.mode = AppMode::Settings;
        state.settings_tab = SettingsTab::Presets;
        let (handle, view, _) = mount_sized(cx, 900.0, 600.0, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let presets_surface = format!("issue-353-presets-900x600-{}%", (scale * 100.0) as u32);
            let preset_actions = [
                "settings-new-preset-btn",
                "settings-reset-builtin-presets-btn",
            ];
            let mut violations =
                check_within_viewport(window, &presets_surface, &preset_actions, 900.0, 600.0);
            violations.extend(check_within_container(
                window,
                &presets_surface,
                "shale-settings-view",
                &preset_actions,
            ));
            assert_no_violations(&violations);

            view.update(cx, |v, cx| {
                v.state_mut().settings_tab = SettingsTab::Prompts;
                cx.notify();
            });
            window.render_frame(cx);
            let prompts_surface = format!("issue-353-prompts-900x600-{}%", (scale * 100.0) as u32);
            let prompt_actions = [
                "settings-prompt-export-json-btn",
                "settings-prompt-import-merge-btn",
                "settings-prompt-import-replace-btn",
            ];
            let mut pv =
                check_within_viewport(window, &prompts_surface, &prompt_actions, 900.0, 600.0);
            pv.extend(check_within_container(
                window,
                &prompts_surface,
                "settings-prompt-json-io",
                &prompt_actions,
            ));
            assert_no_violations(&pv);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
#[ignore = "tracks #354: Markdown table short numeric cells currently wrap across lines at 140% scale on main"]
fn issue_354_benchmark_10k_markdown_table_keeps_short_cells_intact_at_140_scale(
    cx: &mut TestAppContext,
) {
    for (w, h) in [(1440.0_f32, 900.0_f32), (900.0, 600.0)] {
        let mut state = benchmark_10k_state();
        state.ui_font_scale = 1.4;
        state.sidebar_collapsed = false;
        let (handle, view, _) = mount_sized(cx, w, h, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            window.render_frame(cx);

            let surface = format!("issue-354-bench10k-{w:.0}x{h:.0}-140%");
            let violations = check_short_table_cells_intact(
                window,
                &surface,
                "Metric",
                BENCH10K_SHORT_TABLE_CELLS,
                SINGLE_LINE_HEIGHT_RATIO,
            );
            assert_no_violations(&violations);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
#[ignore = "tracks #356: 4-column Arena model headers currently shrink below readable width at 900x600 and 140% scale on main"]
fn issue_356_arena_four_columns_keep_readable_model_headers_at_900x600_140_scale(
    cx: &mut TestAppContext,
) {
    let mut state = showcase_state(1.4);
    state.mode = AppMode::Arena;
    let (handle, _view, _) = mount_sized(cx, 900.0, 600.0, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let surface = "issue-356-arena-900x600-140%";
        let mut violations = Vec::new();
        for idx in 0..4 {
            let id = format!("arena-col-model-{idx}");
            violations.extend(check_min_size(window, surface, &id, 72.0, 20.0));
        }
        assert_no_violations(&violations);
    })
    .unwrap();
}
