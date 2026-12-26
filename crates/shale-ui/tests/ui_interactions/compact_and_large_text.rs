//! Geometry, bounds containment, overflow, and intact-cell regression checks for
//! compact viewports (`900x600`, `1024x700`, `680x420`) and `140%` UI font scale,
//! paired with wide-viewport controls (`1440x900`, `900x650`).
//!
//! The checks state rules (inside the window or reachable by scrolling, no overlap, no cut
//! text) rather than positions, so a layout may change as long as it stays usable.

use super::helpers::*;
use super::layout_audit::*;
use super::*;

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

/// Clicks just inside the right edge of a control. The left group of the Quick Ask footer clips
/// its content, which bounds do not show, but a cut edge does not receive the click.
fn click_right_edge(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App, id: &'static str) {
    let bounds = window.find(id).bounds();
    let offset = point(bounds.size.width - px(2.), bounds.size.height / 2.);
    window.click_at(id, offset, cx);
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
        let (handle, view, _) = mount_window_with_size(cx, state, size(px(1440.0), px(900.0)));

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
            let initial_mcp = view.read(cx).state().connected_mcp_tool_count() > 0;
            let initial_rag = view.read(cx).state().knowledge_rag_enabled;
            window.click("composer-mcp-toggle", cx);
            window.click("composer-knowledge-toggle", cx);
            assert_ne!(
                view.read(cx).state().connected_mcp_tool_count() > 0,
                initial_mcp
            );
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
        let (handle, view, _) = mount_window_with_size(cx, state, size(px(1440.0), px(900.0)));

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

/// Checks that every Arena column can be brought into view and is readable and usable there.
/// Columns that share the window must all show at once; otherwise the jump buttons must reach them.
fn audit_arena(
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
    surface: &str,
    w: f32,
    h: f32,
) -> Vec<LayoutViolation> {
    let mut violations = audit_titlebar(window, surface, w, h);
    violations.extend(check_within_viewport(
        window,
        surface,
        &["shale-arena-view", "arena-columns-viewport"],
        w,
        h,
    ));
    let columns_scroll = window.try_find("arena-column-nav").is_some();
    if columns_scroll {
        violations.extend(check_within_viewport(
            window,
            surface,
            &[
                "arena-col-nav-0",
                "arena-col-nav-1",
                "arena-col-nav-2",
                "arena-col-nav-3",
            ],
            w,
            h,
        ));
    }
    let mut badges = 0;
    for idx in 0..4 {
        if columns_scroll {
            window.click(
                gpui_kit::SharedString::from(format!("arena-col-nav-{idx}")),
                cx,
            );
            window.render_frame(cx);
        }
        violations.extend(audit_arena_column(window, surface, idx, w, h));
        violations.extend(check_reply_text_reachable(window, cx, surface, idx));
        for kind in ["fastest", "cheapest"] {
            let id = gpui_kit::SharedString::from(format!("arena-badge-{kind}-{idx}"));
            badges += usize::from(window.try_find(id).is_some());
        }
    }
    assert!(
        badges >= 2,
        "{surface}: the demo Arena must show its badges"
    );
    violations
}

/// One line of code that is wider than a column at every size in this file.
fn long_code_line() -> String {
    "x".repeat(120)
}

/// The demo Arena, with a short and a long code line at the start of every reply.
fn arena_state(scale: f32) -> shale_ui::ShaleUiState {
    let mut state = showcase_state(scale);
    state.mode = AppMode::Arena;
    state.reduced_motion = true;
    let long = long_code_line();
    let session = state.arena_session.as_mut().expect("demo arena session");
    for column in &mut session.columns {
        column.content = format!(
            "```text\nend\n```\n\n```text\n{long}\n```\n\n{}",
            column.content
        );
    }
    state
}

/// Checks that the right end of every text in reply `idx` shows, or shows after a sideways swipe
/// over that text. Code lines keep their length and scroll inside their block.
fn check_reply_text_reachable(
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
    surface: &str,
    idx: usize,
) -> Vec<LayoutViolation> {
    let body_id = format!("arena-col-body-{idx}");
    let body_element = gpui_kit::SharedString::from(body_id.clone());
    let body = Rect::from_bounds(window.find(body_element.clone()).bounds());
    let scope = gpui_kit::ElementId::from(body_element);
    let reply_texts = |window: &gpui_kit::Window| -> Vec<(String, Rect)> {
        gpui_kit::base::test_support::texts(window)
            .iter()
            .filter(|text| text.path().contains(&scope))
            .map(|text| (text.text().to_owned(), Rect::from_bounds(text.bounds())))
            .collect()
    };
    let place = |window: &gpui_kit::Window, wanted: &str| -> Rect {
        reply_texts(window)
            .into_iter()
            .find(|(text, _)| text.trim() == wanted.trim())
            .unwrap_or_else(|| panic!("{surface}: reply {idx} does not paint {wanted:?}"))
            .1
    };
    let wheel = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App, y: f32, dx, dy| {
        let event = gpui::ScrollEvent {
            position: point(px((body.left + body.right) / 2.0), px(y)),
            delta: gpui_kit::ScrollDelta::Pixels(point(px(dx), px(dy))),
            ..Default::default()
        };
        window.dispatch_event(gpui_kit::PlatformInput::Scroll(event), cx);
        window.render_frame(cx);
    };
    let mut violations = Vec::new();
    let mut report = |text: &str, detail: String| {
        violations.push(LayoutViolation {
            surface: surface.to_owned(),
            element_id: body_id.clone(),
            detail: format!("{:?} {detail}", text.chars().take(40).collect::<String>()),
        });
    };

    // A line this long is wider than the reply or takes several lines. If its box is neither, the
    // text runs out of the box and is cut where nothing can scroll to it.
    let long = long_code_line();
    let one_line = place(window, "end").height;
    let long_box = place(window, &long);
    if long_box.width <= body.width
        && !is_wrapped_height(long_box.height, one_line, SINGLE_LINE_HEIGHT_RATIO)
    {
        report(&long, "is cut at the edge of its block".to_owned());
    }

    for (text, rect) in reply_texts(window) {
        if rect.left >= body.left - BOUNDS_EPSILON && rect.right <= body.right + BOUNDS_EPSILON {
            continue;
        }
        // Bring the text to the middle of the reply if it is lower, then swipe over it.
        let middle = (body.top + body.bottom) / 2.0;
        wheel(window, cx, middle, 0.0, (middle - rect.top).min(0.0));
        let shown = place(window, &text);
        let y = (shown.top + 4.0).clamp(body.top + 1.0, body.bottom - 1.0);
        wheel(window, cx, y, -10_000.0, 0.0);
        let end = place(window, &text).right;
        if end > body.right + BOUNDS_EPSILON {
            report(
                &text,
                format!(
                    "stays cut off after a swipe: right={end:.1} > {:.1}",
                    body.right
                ),
            );
        }
    }
    violations
}

fn pick_arena_winner(
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
    view: &Entity<ShaleRootView>,
    idx: usize,
) {
    if window.try_find("arena-column-nav").is_some() {
        window.click(
            gpui_kit::SharedString::from(format!("arena-col-nav-{idx}")),
            cx,
        );
    }
    window.click(
        gpui_kit::SharedString::from(format!("arena-pick-winner-{idx}")),
        cx,
    );
    let session = view.read(cx).state().arena_session.as_ref();
    assert_eq!(session.and_then(|s| s.winner), Some(idx));
}

#[gpui_kit::test]
fn arena_columns_are_reachable_and_readable_at_1440x900_and_1024x700(cx: &mut TestAppContext) {
    for (w, h) in [(1440.0_f32, 900.0_f32), (1024.0, 700.0)] {
        for scale in [1.0_f32, 1.4_f32] {
            let state = arena_state(scale);
            let (handle, view, _) = mount_window_with_size(cx, state, size(px(w), px(h)));
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                let surface = format!("arena-4col-{w:.0}x{h:.0}-{}%", (scale * 100.0) as u32);
                let violations = audit_arena(window, cx, &surface, w, h);
                assert_no_violations(&violations);
                pick_arena_winner(window, cx, &view, 2);
            })
            .unwrap();
        }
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

            click_right_edge(window, cx, "quick-ask-promote");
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
        let (handle, view, _) = mount_window_with_size(cx, state, size(px(1024.0), px(700.0)));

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
            let initial_mcp = view.read(cx).state().connected_mcp_tool_count() > 0;
            let initial_rag = view.read(cx).state().knowledge_rag_enabled;
            window.click("composer-mcp-toggle", cx);
            window.click("composer-knowledge-toggle", cx);
            assert_ne!(
                view.read(cx).state().connected_mcp_tool_count() > 0,
                initial_mcp
            );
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
        let (handle, view, _) = mount_window_with_size(cx, state, size(px(900.0), px(600.0)));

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
            violations.extend(audit_composer_toolbar_strict(
                window, &surface, 900.0, 600.0, true, false,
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
            ev.extend(audit_composer_toolbar_strict(
                window,
                &empty_surface,
                900.0,
                600.0,
                true,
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
    for (w, h) in [(1440.0_f32, 900.0_f32), (900.0, 600.0)] {
        let mut state = benchmark_10k_state();
        state.ui_font_scale = 1.0;
        state.sidebar_collapsed = false;
        let (handle, view, _) = mount_window_with_size(cx, state, size(px(w), px(h)));

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            window.render_frame(cx);

            let surface = format!("bench10k-{w:.0}x{h:.0}-100%");
            let mut violations = audit_titlebar(window, &surface, w, h);
            violations.extend(audit_composer_toolbar_strict(
                window, &surface, w, h, false, true,
            ));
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
fn compact_settings_navigation_stays_reachable_at_1024x700_and_900x600(cx: &mut TestAppContext) {
    for (w, h) in [(1024.0_f32, 700.0_f32), (900.0, 600.0)] {
        for scale in [1.0_f32, 1.4_f32] {
            let mut state = showcase_state(scale);
            state.mode = AppMode::Settings;
            state.settings_tab = SettingsTab::Prompts;
            let (handle, view, _) = mount_window_with_size(cx, state, size(px(w), px(h)));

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

            click_right_edge(window, cx, "quick-ask-promote");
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
// Regression gates for the layout bugs #350, #352, #353, #354 and #356 at the sizes where
// they were reported.
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn issue_350_standalone_quick_ask_680x420_long_response_keeps_footer_in_viewport(
    cx: &mut TestAppContext,
) {
    for scale in [1.0_f32, 1.4_f32] {
        let state = long_response_quick_ask_state(scale);
        let (handle, _view, commands) = mount_standalone_quick_ask(cx, 680.0, 420.0, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let surface = format!("issue-350-qa-680x420-{}%", (scale * 100.0) as u32);
            let violations = audit_quick_ask_footer(window, &surface, 680.0, 420.0);
            assert_no_violations(&violations);
            click_right_edge(window, cx, "quick-ask-promote");
        })
        .unwrap();
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::PromoteQuickAsk { .. })),
            "the footer action must work at {}%",
            (scale * 100.0) as u32
        );
    }
}

#[gpui_kit::test]
fn issue_650_standalone_quick_ask_schema_banner_keeps_footer_in_viewport(cx: &mut TestAppContext) {
    for scale in [1.0_f32, 1.4_f32] {
        let mut state = long_response_quick_ask_state(scale);
        state.schema_updated_restart_required = Some((26, 25));
        let (handle, _view, _commands) = mount_standalone_quick_ask(cx, 680.0, 420.0, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let banner = Rect::from_bounds(window.find("schema-updated-banner").bounds());
            let card = Rect::from_bounds(window.find("shale-quick-ask-card").bounds());
            assert!(
                banner.top >= 0.0 && banner.bottom <= card.top + 0.5,
                "banner ({banner:?}) must sit above card ({card:?}) at {}%",
                (scale * 100.0) as u32
            );
            assert!(
                card.bottom <= 420.0,
                "card ({card:?}) must stay inside 680x420 at {}%",
                (scale * 100.0) as u32
            );
            let surface = format!("issue-650-qa-banner-680x420-{}%", (scale * 100.0) as u32);
            let violations = audit_quick_ask_footer(window, &surface, 680.0, 420.0);
            assert_no_violations(&violations);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn issue_352_compact_900x600_composer_toolbar_keeps_mcp_and_rag_unclipped(cx: &mut TestAppContext) {
    let mut violations = Vec::new();
    for scale in [1.0_f32, 1.4_f32] {
        let state = showcase_state(scale);
        let (handle, view, _) = mount_window_with_size(cx, state, size(px(900.0), px(600.0)));

        cx.update_window(handle.into(), |_, window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            let surface = format!("issue-352-showcase-900x600-{}%", (scale * 100.0) as u32);
            violations.extend(audit_composer_toolbar_strict(
                window, &surface, 900.0, 600.0, true, false,
            ));
        })
        .unwrap();

        let mut bench = benchmark_10k_state();
        bench.ui_font_scale = scale;
        bench.sidebar_collapsed = false;
        let (b_handle, b_view, _) = mount_window_with_size(cx, bench, size(px(900.0), px(600.0)));
        cx.update_window(b_handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let scroller = b_view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            let surface = format!("issue-352-bench10k-900x600-{}%", (scale * 100.0) as u32);
            violations.extend(audit_composer_toolbar_strict(
                window, &surface, 900.0, 600.0, false, true,
            ));
        })
        .unwrap();
    }
    assert_no_violations(&violations);
}

/// Scrolls the Settings page until `id` is completely inside it, as a user would, and lists what
/// still keeps it from showing. Width never gets help: the page scrolls only up and down.
fn scroll_settings_to_control(
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
    surface: &str,
    id: &'static str,
) -> Vec<LayoutViolation> {
    let area = Rect::from_bounds(window.find("shale-settings-view").bounds());
    for _ in 0..40 {
        let control = Rect::from_bounds(window.find(id).bounds());
        let dy = if control.bottom > area.bottom {
            -80.
        } else if control.top < area.top {
            80.
        } else {
            break;
        };
        window.scroll(
            "shale-settings-view",
            gpui_kit::ScrollDelta::Pixels(point(px(0.), px(dy))),
            cx,
        );
    }
    let mut violations = check_within_container(window, surface, "shale-settings-view", &[id]);
    violations.extend(check_within_viewport(window, surface, &[id], 900.0, 600.0));
    violations
}

#[gpui_kit::test]
fn issue_353_settings_presets_and_prompts_stay_within_pane_at_900x600(cx: &mut TestAppContext) {
    let mut violations = Vec::new();
    for scale in [1.0_f32, 1.4_f32] {
        for (tab, actions) in [
            (
                SettingsTab::Presets,
                &[
                    "settings-new-preset-btn",
                    "settings-reset-builtin-presets-btn",
                ] as &[&'static str],
            ),
            (
                SettingsTab::Prompts,
                &[
                    "settings-prompt-export-json-btn",
                    "settings-prompt-import-merge-btn",
                    "settings-prompt-import-replace-btn",
                ],
            ),
        ] {
            let mut state = showcase_state(scale);
            state.mode = AppMode::Settings;
            state.settings_tab = tab;
            let (handle, _view, _) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                let surface = format!("issue-353-{tab:?}-900x600-{}%", (scale * 100.0) as u32);
                violations.extend(check_horizontal_order_no_overlap(window, &surface, actions));
                violations.extend(check_accessible_names(window, &surface, actions));
                for id in actions {
                    violations.extend(scroll_settings_to_control(window, cx, &surface, id));
                }
            })
            .unwrap();
        }
    }
    assert_no_violations(&violations);
}

#[gpui_kit::test]
fn issue_354_benchmark_10k_markdown_table_keeps_short_cells_intact_at_140_scale(
    cx: &mut TestAppContext,
) {
    let mut violations = Vec::new();
    for (w, h) in [(1440.0_f32, 900.0_f32), (900.0, 600.0)] {
        let mut state = benchmark_10k_state();
        state.ui_font_scale = 1.4;
        state.sidebar_collapsed = false;
        let (handle, view, _) = mount_window_with_size(cx, state, size(px(w), px(h)));

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            window.render_frame(cx);

            let surface = format!("issue-354-bench10k-{w:.0}x{h:.0}-140%");
            violations.extend(check_short_table_cells_intact(
                window,
                &surface,
                "Metric",
                BENCH10K_SHORT_TABLE_CELLS,
                SINGLE_LINE_HEIGHT_RATIO,
            ));
        })
        .unwrap();
    }
    assert_no_violations(&violations);
}

#[gpui_kit::test]
fn issue_356_arena_keeps_models_badges_code_and_actions_readable_at_900x600(
    cx: &mut TestAppContext,
) {
    let mut violations = Vec::new();
    for scale in [1.0_f32, 1.4_f32] {
        let state = arena_state(scale);
        let (handle, view, _) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let surface = format!("issue-356-arena-900x600-{}%", (scale * 100.0) as u32);
            violations.extend(audit_arena(window, cx, &surface, 900.0, 600.0));
            pick_arena_winner(window, cx, &view, 2);
        })
        .unwrap();
    }
    assert_no_violations(&violations);
}
