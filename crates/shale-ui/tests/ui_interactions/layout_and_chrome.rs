use super::helpers::*;
use super::*;

#[gpui_kit::test]
fn mode_switching_cycles_all_workspace_modes(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert!(window.try_find("shale-thread-pane").is_some());
        // Titlebar mode switcher is decluttered to 2 tabs: Chat | Arena
        assert!(window.try_find("mode-chat").is_some());
        assert!(window.try_find("mode-arena").is_some());
        assert!(window.try_find("mode-quick-ask").is_none());
        assert!(window.try_find("mode-settings").is_none());

        window.click("mode-arena", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        assert!(window.try_find("shale-arena-view").is_some());

        window.click("titlebar-quick-ask", cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        assert!(window.try_find("shale-quick-ask-card").is_some());
        assert!(window.try_find("shale-arena-view").is_some());

        window.click("sidebar-settings", cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert!(window.try_find("shale-settings-view").is_some());

        window.click("mode-chat", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
    })
    .unwrap();
}

#[gpui_kit::test]
fn responsive_layout_at_1024x700_and_900x600_auto_collapses_inspector(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });

    for (w, h) in [(1024.0_f32, 700.0_f32), (900.0_f32, 600.0_f32)] {
        let mut content = None;
        let handle = cx.open_window(size(px(w), px(h)), |window, cx| {
            let view = cx.new(|cx| {
                ShaleRootView::with_state(demo_showcase_state(), Arc::new(|_| {}), window, cx)
            });
            content = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = content.expect("root view mounted");

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // Inspector auto-collapses below 1180px so chat pane stays roomy (#30)
            assert!(window.try_find("shale-inspector").is_none());
            assert!(window.try_find("shale-thread-pane").is_some());

            // User can still explicitly toggle Inspector open if desired
            window.click("toggle-inspector", cx);
            assert!(window.try_find("shale-inspector").is_some());
            window.click("toggle-inspector", cx);
            assert!(window.try_find("shale-inspector").is_none());

            // Cycle Arena, Settings (Usage & Cost, Providers, Appearance), Quick Ask, Empty State
            window.click("mode-arena", cx);
            assert!(window.try_find("shale-arena-view").is_some());

            window.click("sidebar-settings", cx);
            window.click("settings-nav-Usage & Cost", cx);
            assert!(window.try_find("settings-usage-cost").is_some());
            window.click("settings-nav-Providers", cx);
            window.click("settings-nav-Appearance", cx);
            assert!(window.try_find("settings-appearance-view").is_some());

            window.click("titlebar-quick-ask", cx);
            assert!(window.try_find("shale-quick-ask-card").is_some());
            window.press("escape", cx);
            assert!(window.try_find("settings-appearance-view").is_some());

            // Empty state renders cleanly at compact widths
            window.click("mode-chat", cx);
            view.update(cx, |v, cx| {
                v.state_mut().active_tree = None;
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find("shale-empty-state").is_some());
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn perf_chip_is_off_by_default_and_measures_real_fps_when_toggled(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.perf.rss_mb = 42.0;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // 1. Perf chip is OFF by default.
        assert!(!view.read(cx).state().show_perf_chip);
        assert!(window.try_find("titlebar-perf-chip").is_none());

        // 2. Toggle ON via Cmd/Ctrl+Shift+P shortcut -> chip renders with honest "--" before frame samples.
        window.press(&mod_shortcut("shift-p"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().show_perf_chip);
        let chip = window.find("titlebar-perf-chip");
        let initial_label = chip.label().unwrap_or_default().to_owned();
        assert!(
            initial_label.contains("42 MB · --"),
            "expected honest '--' before frame intervals are measured, got: {initial_label}"
        );
        assert!(
            !initial_label.contains("120 fps"),
            "must never display hardcoded 120 fps before measurement: {initial_label}"
        );

        // 3. Feed measured 60 fps frame timestamps (16.667ms intervals) -> chip updates to real readout.
        let t0 = Instant::now();
        view.update(cx, |v, cx| {
            v.record_frame_timestamp(t0, cx);
            v.record_frame_timestamp(t0 + std::time::Duration::from_micros(16_667), cx);
        });
        window.render_frame(cx);
        let measured_label = window
            .find("titlebar-perf-chip")
            .label()
            .unwrap_or_default()
            .to_owned();
        assert!(
            measured_label.contains("60 fps"),
            "expected measured ~60 fps readout, got: {measured_label}"
        );
        assert!(
            measured_label.contains("avg 16.7 ms"),
            "expected avg frame time in accessibility label, got: {measured_label}"
        );

        // 4. Toggle OFF via Command Palette -> chip hides and stale FPS clears.
        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        let palette_input = view.read(cx).palette_input().clone();
        palette_input.update(cx, |input, cx| {
            input.set_value("Toggle Performance Chip", window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().show_perf_chip);
        assert_eq!(view.read(cx).state().perf.fps, None);
        assert!(window.try_find("titlebar-perf-chip").is_none());

        // 5. Toggle back ON via Settings -> General switch.
        view.update(cx, |v, cx| {
            v.state_mut().settings_tab = SettingsTab::General;
            v.set_mode(AppMode::Settings, window, cx);
        });
        window.render_frame(cx);
        window.click("general-perf-chip", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().show_perf_chip);
        assert!(window.try_find("titlebar-perf-chip").is_some());
    })
    .unwrap();

    let saved_flags: Vec<bool> = commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|cmd| match cmd {
            AppCommand::SavePreferences { preferences, .. } => Some(preferences.show_perf_chip),
            _ => None,
        })
        .collect();
    assert_eq!(saved_flags, vec![true, false, true]);
}

#[gpui_kit::test]
fn issue_163_titlebar_simplified_no_duplicate_model_picker_and_perf_chip_off_by_default(
    cx: &mut TestAppContext,
) {
    // Both default state and demo showcase state must default the perf chip to off.
    assert!(!shale_ui::ShaleUiState::default().show_perf_chip);
    assert!(!shale_core::AppPreferences::default().show_perf_chip);
    let state = demo_showcase_state();
    assert!(!state.show_perf_chip);

    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Mode tabs: only Chat and Arena (no Settings or Quick Ask peer tabs).
        assert!(window.try_find("mode-chat").is_some());
        assert!(window.try_find("mode-arena").is_some());
        assert!(window.try_find("mode-settings").is_none());
        assert!(window.try_find("mode-quick-ask").is_none());

        // Single model picker lives in the composer, never duplicated in the title bar.
        assert!(window.try_find("titlebar-model-pill").is_none());
        assert!(window.try_find("composer-model-picker").is_some());

        // Perf readout is hidden by default, and toggles cleanly on/off via shortcut.
        assert!(window.try_find("titlebar-perf-chip").is_none());
        window.press(&mod_shortcut("shift-p"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().show_perf_chip);
        assert!(window.try_find("titlebar-perf-chip").is_some());
        window.press(&mod_shortcut("shift-p"), cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().show_perf_chip);
        assert!(window.try_find("titlebar-perf-chip").is_none());

        // Settings gear icon in the title bar works even when the sidebar is collapsed.
        window.click("toggle-sidebar", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().sidebar_collapsed);
        window.click("titlebar-settings", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert!(window.try_find("shale-settings-view").is_some());

        // Clicking the Settings gear again returns to Chat.
        window.click("titlebar-settings", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
    })
    .unwrap();
}

#[gpui_kit::test]
fn resize_to_1024x700_auto_hides_inspector_and_keeps_empty_state_composer_in_bounds(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.active_tree = None;
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = false;

    let (handle, _view, _commands) = mount_window(cx, state);

    let assert_composer_and_header_in_bounds = |window: &gpui_kit::Window, vw: f32, vh: f32| {
        let composer = window.find("shale-composer");
        let card = window.find("shale-composer-card");
        let send_btn = window.find("composer-send-btn");
        let scroll = window.find("empty-state-scroll");
        let header = window.find("empty-state-header");

        let composer_top: f32 = composer.bounds().top().into();
        let composer_bottom: f32 = composer.bounds().bottom().into();
        let card_bottom: f32 = card.bounds().bottom().into();
        let send_bottom: f32 = send_btn.bounds().bottom().into();
        let send_right: f32 = send_btn.bounds().right().into();
        let scroll_top: f32 = scroll.bounds().top().into();
        let header_top: f32 = header.bounds().top().into();

        assert!(
            composer_top >= 0.0 && composer_bottom <= vh + 0.5,
            "composer [{composer_top}..{composer_bottom}] must stay inside viewport height {vh}"
        );
        assert!(
            card_bottom <= vh + 0.5,
            "composer card bottom {card_bottom} must stay inside viewport height {vh}"
        );
        assert!(
            send_bottom <= vh + 0.5 && send_right <= vw + 0.5,
            "send button ({send_right}, {send_bottom}) must stay inside {vw}x{vh}"
        );
        assert!(
            header_top >= scroll_top - 0.5,
            "empty-state header top {header_top} must not be clipped above scroll top {scroll_top}"
        );
    };

    let win: gpui_kit::AnyWindowHandle = handle.into();

    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-empty-state").is_some());
        assert!(window.try_find("shale-inspector").is_some());
        assert_composer_and_header_in_bounds(window, 1440.0, 900.0);
    })
    .unwrap();

    // Runtime resize from 1440x900 -> 1024x700 auto-hides the inspector.
    cx.simulate_window_resize(win, size(px(1024.), px(700.)));
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-inspector").is_none());
        assert_composer_and_header_in_bounds(window, 1024.0, 700.0);

        // User manually toggles inspector open at 1024x700: cards stack vertically,
        // empty state scrolls, and composer + send button remain fully inside 1024x700.
        window.click("toggle-inspector", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-inspector").is_some());
        assert_composer_and_header_in_bounds(window, 1024.0, 700.0);
    })
    .unwrap();

    // Resizing to an even narrower/shorter window respects the manual toggle
    // and STILL keeps the composer inside the window bounds.
    cx.simulate_window_resize(win, size(px(900.), px(600.)));
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-inspector").is_some());
        assert_composer_and_header_in_bounds(window, 900.0, 600.0);
    })
    .unwrap();

    // Widening back to 1440x900 clears the narrow pin; shrinking back to 1024x700
    // auto-hides the inspector again.
    cx.simulate_window_resize(win, size(px(1440.), px(900.)));
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-inspector").is_some());
    })
    .unwrap();

    cx.simulate_window_resize(win, size(px(1024.), px(700.)));
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-inspector").is_none());
        assert_composer_and_header_in_bounds(window, 1024.0, 700.0);
    })
    .unwrap();

    // Widening back to 1440x900, manually closing inspector, then resizing keeps it closed.
    cx.simulate_window_resize(win, size(px(1440.), px(900.)));
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        window.click("toggle-inspector", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-inspector").is_none());
    })
    .unwrap();

    cx.simulate_window_resize(win, size(px(1024.), px(700.)));
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-inspector").is_none());
    })
    .unwrap();

    cx.simulate_window_resize(win, size(px(1440.), px(900.)));
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-inspector").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_163_titlebar_does_not_shift_horizontally_when_model_or_perf_chip_changes(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    // Add models with drastically different name lengths to stress horizontal stability.
    state.models.push(shale_core::ModelInfo {
        id: "short-m".into(),
        provider_kind: ProviderKind::OpenAi,
        display_name: "M1".into(),
        context_window: 128_000,
        max_output_tokens: 4096,
        supports_vision: Some(false),
        supports_tools: true,
        supports_reasoning: false,
        supports_image_output: false,
        pricing: None,
    });
    state.models.push(shale_core::ModelInfo {
        id: "very-long-model-name-for-jitter-test".into(),
        provider_kind: ProviderKind::Anthropic,
        display_name: "Shale Ultra Long Benchmark Model Name (Extended Context Preview)".into(),
        context_window: 200_000,
        max_output_tokens: 8192,
        supports_vision: Some(true),
        supports_tools: true,
        supports_reasoning: true,
        supports_image_output: false,
        pricing: None,
    });

    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let snapshot_x = |window: &mut gpui_kit::Window| -> Vec<(&'static str, f32)> {
            [
                "mode-switcher",
                "mode-chat",
                "mode-arena",
                "titlebar-quick-ask",
                "toggle-theme",
                "toggle-inspector",
                "titlebar-settings",
            ]
            .into_iter()
            .map(|id| {
                let bounds = window
                    .try_find(id)
                    .unwrap_or_else(|| panic!("expected titlebar element {id}"))
                    .bounds();
                let x: f32 = bounds.origin.x.into();
                (id, x)
            })
            .collect()
        };

        let baseline = snapshot_x(window);

        // Cycle through all models via the composer model picker; nothing in the title bar may move.
        let model_count = view.read(cx).state().models.len();
        for _ in 0..model_count {
            window.click("composer-model-picker", cx);
            window.render_frame(cx);
            assert_eq!(
                snapshot_x(window),
                baseline,
                "title bar element shifted horizontally after model change"
            );
        }

        // Toggle perf chip on: center mode switcher and right-hand icon buttons must not shift.
        window.press(&mod_shortcut("shift-p"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().show_perf_chip);
        assert!(window.try_find("titlebar-perf-chip").is_some());
        assert_eq!(
            snapshot_x(window),
            baseline,
            "title bar element shifted horizontally after toggling perf chip"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn titlebar_mode_tabs_and_composer_chips_stay_stable_across_model_name_lengths(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.models = vec![
        shale_core::ModelInfo {
            id: "o3".into(),
            provider_kind: ProviderKind::OpenAi,
            display_name: "o3".into(),
            context_window: 200_000,
            max_output_tokens: 16_384,
            pricing: None,
            supports_tools: true,
            supports_vision: Some(true),
            supports_reasoning: true,
            supports_image_output: false,
        },
        shale_core::ModelInfo {
            id: "claude-sonnet-4".into(),
            provider_kind: ProviderKind::Anthropic,
            display_name: "Claude Sonnet 4".into(),
            context_window: 200_000,
            max_output_tokens: 16_384,
            pricing: None,
            supports_tools: true,
            supports_vision: Some(true),
            supports_reasoning: true,
            supports_image_output: false,
        },
        shale_core::ModelInfo {
            id: "shale-mock-delta-long".into(),
            provider_kind: ProviderKind::Ollama,
            display_name: "Shale Mock Delta (SQLite + Rust Long Display Name)".into(),
            context_window: 128_000,
            max_output_tokens: 8_192,
            pricing: None,
            supports_tools: true,
            supports_vision: Some(false),
            supports_reasoning: true,
            supports_image_output: false,
        },
    ];
    state.active_provider = ProviderKind::OpenAi;
    state.active_model_id = "o3".into();

    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let ids = [
            "mode-switcher",
            "mode-chat",
            "mode-arena",
            "composer-model-picker",
            "composer-preset-pill",
            "composer-mcp-toggle",
            "composer-knowledge-toggle",
        ];

        let snapshot_bounds = |window: &gpui_kit::Window| -> Vec<(&'static str, f32, f32)> {
            ids.iter()
                .map(|id| {
                    let b = window.find(*id).bounds();
                    (*id, f32::from(b.origin.x), f32::from(b.size.width))
                })
                .collect()
        };

        let baseline = snapshot_bounds(window);
        assert_eq!(
            window.find("composer-model-picker").label(),
            Some("Active model: o3")
        );

        // Switch from short ("o3") -> medium ("Claude Sonnet 4") via composer model picker popover.
        window.click("composer-model-picker", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_some());
        let search_input = view.read(cx).model_picker_input().clone();
        search_input.update(cx, |s, cx| s.set_value("Claude Sonnet 4", window, cx));
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("composer-model-picker").label(),
            Some("Active model: Claude Sonnet 4")
        );
        let after_medium = snapshot_bounds(window);
        for ((id, x0, w0), (_, x1, w1)) in baseline.iter().zip(after_medium.iter()) {
            assert!(
                (x0 - x1).abs() < 0.5 && (w0 - w1).abs() < 0.5,
                "{id} shifted after switching to medium model: baseline=({x0}, {w0}) vs ({x1}, {w1})"
            );
        }

        // Switch from medium -> very long ("Shale Mock Delta (SQLite + Rust Long Display Name)") via composer model picker popover.
        window.click("composer-model-picker", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_some());
        search_input.update(cx, |s, cx| s.set_value("Shale Mock Delta", window, cx));
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("composer-model-picker").label(),
            Some("Active model: Shale Mock Delta (SQLite + Rust Long Display Name)")
        );
        let after_long = snapshot_bounds(window);
        for ((id, x0, w0), (_, x1, w1)) in baseline.iter().zip(after_long.iter()) {
            assert!(
                (x0 - x1).abs() < 0.5 && (w0 - w1).abs() < 0.5,
                "{id} shifted after switching to long model: baseline=({x0}, {w0}) vs ({x1}, {w1})"
            );
        }

        // Toggling the perf chip in the right cluster must also leave the centered mode tabs unmoved.
        view.update(cx, |v, cx| {
            v.state.show_perf_chip = !v.state.show_perf_chip;
            cx.notify();
        });
        window.render_frame(cx);
        for (id, x0, w0) in baseline.iter().take(3) {
            let b = window.find(*id).bounds();
            let (x1, w1) = (f32::from(b.origin.x), f32::from(b.size.width));
            assert!(
                (x0 - x1).abs() < 0.5 && (w0 - w1).abs() < 0.5,
                "{id} shifted after toggling perf chip: baseline=({x0}, {w0}) vs ({x1}, {w1})"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn titlebar_and_composer_widths_stay_stable_at_compact_viewport(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });

    let mut state = demo_showcase_state();
    state.models = vec![
        shale_core::ModelInfo {
            id: "o3".into(),
            provider_kind: ProviderKind::OpenAi,
            display_name: "o3".into(),
            context_window: 200_000,
            max_output_tokens: 16_384,
            pricing: None,
            supports_tools: true,
            supports_vision: Some(true),
            supports_reasoning: true,
            supports_image_output: false,
        },
        shale_core::ModelInfo {
            id: "very-long-model".into(),
            provider_kind: ProviderKind::Ollama,
            display_name: "Shale Mock Delta (SQLite + Rust Long Display Name)".into(),
            context_window: 128_000,
            max_output_tokens: 8_192,
            pricing: None,
            supports_tools: true,
            supports_vision: Some(false),
            supports_reasoning: true,
            supports_image_output: false,
        },
    ];
    state.active_provider = ProviderKind::OpenAi;
    state.active_model_id = "o3".into();

    let cb: CommandCallback = Arc::new(|_| {});
    let handle = cx.open_window(size(px(1024.), px(700.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, cb, window, cx));
        Root::new(view, window, cx)
    });

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let ids = [
            "mode-switcher",
            "mode-chat",
            "mode-arena",
            "composer-model-picker",
            "composer-preset-pill",
            "composer-mcp-toggle",
        ];

        let baseline: Vec<(&'static str, f32, f32)> = ids
            .iter()
            .map(|id| {
                let b = window.find(*id).bounds();
                (*id, f32::from(b.origin.x), f32::from(b.size.width))
            })
            .collect();

        window.click("composer-model-picker", cx);
        window.render_frame(cx);

        for (id, x0, w0) in baseline {
            let b = window.find(id).bounds();
            let (x1, w1) = (f32::from(b.origin.x), f32::from(b.size.width));
            assert!(
                (x0 - x1).abs() < 0.5 && (w0 - w1).abs() < 0.5,
                "compact viewport: {id} shifted from ({x0}, {w0}) to ({x1}, {w1})"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn panel_transitions_and_reduced_motion_snap_cleanly(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.reduced_motion = true;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-inspector").is_none());
        assert!(window.try_find("shale-inspector-collapsed").is_some());

        // Under reduced_motion, toggling inspector open/closed snaps cleanly to final bounds.
        window.click("toggle-inspector", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-inspector").is_some());

        window.click("toggle-inspector", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-inspector").is_none());
        assert!(window.try_find("shale-inspector-collapsed").is_some());

        // Sidebar also snaps cleanly under reduced_motion.
        window.click("toggle-sidebar", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().sidebar_collapsed);
        assert!(window.try_find("shale-sidebar-collapsed").is_some());

        window.click("toggle-sidebar", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().sidebar_collapsed);
        assert!(window.try_find("shale-sidebar").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_364_titlebar_preserves_platform_leading_inset_across_widths_and_fullscreen(
    cx: &mut TestAppContext,
) {
    use shale_ui::views::titlebar::{
        MACOS_TRAFFIC_LIGHTS_INSET, effective_titlebar_left_inset, titlebar_left_inset_override,
    };

    // macOS reserves explicit clearance past both traffic lights and the purple
    // window-sharing indicator; non-macOS leaves gpui-kit's native inset intact.
    assert_eq!(
        titlebar_left_inset_override(true, false, 16.0),
        Some(MACOS_TRAFFIC_LIGHTS_INSET)
    );
    assert_eq!(
        titlebar_left_inset_override(true, true, 16.0),
        Some(MACOS_TRAFFIC_LIGHTS_INSET)
    );
    assert_eq!(titlebar_left_inset_override(false, false, 16.0), None);
    assert_eq!(titlebar_left_inset_override(false, true, 16.0), None);

    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });

    for (vw, vh) in [(1440.0_f32, 900.0_f32), (1024.0, 700.0), (900.0, 600.0)] {
        let mut content = None;
        let handle = cx.open_window(size(px(vw), px(vh)), |window, cx| {
            let view = cx.new(|cx| {
                ShaleRootView::with_state(demo_showcase_state(), Arc::new(|_| {}), window, cx)
            });
            content = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = content.expect("root view mounted");

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);

            let assert_chrome_clear = |window: &gpui_kit::Window, is_fullscreen: bool| {
                let rem_px: f32 = window.rem_size().into();
                let expected_left =
                    effective_titlebar_left_inset(cfg!(target_os = "macos"), is_fullscreen, rem_px);

                let toggle = window.find("toggle-sidebar").bounds();
                let brand = window.find("titlebar-brand").bounds();
                let switcher = window.find("mode-switcher").bounds();

                let toggle_left: f32 = toggle.left().into();
                let toggle_right: f32 = toggle.right().into();
                let brand_left: f32 = brand.left().into();
                let brand_right: f32 = brand.right().into();
                let switcher_left: f32 = switcher.left().into();

                assert!(
                    (toggle_left - expected_left).abs() < 0.5,
                    "viewport {vw}x{vh} (fullscreen={is_fullscreen}): toggle-sidebar left ({toggle_left}) must match expected platform inset ({expected_left})"
                );
                assert!(
                    brand_left >= toggle_right - 0.5,
                    "viewport {vw}x{vh} (fullscreen={is_fullscreen}): Shale wordmark ({brand_left}) must sit cleanly after toggle-sidebar ({toggle_right})"
                );
                assert!(
                    brand_right - brand_left > 40.0,
                    "viewport {vw}x{vh} (fullscreen={is_fullscreen}): Shale wordmark must remain fully visible (width {})",
                    brand_right - brand_left
                );
                assert!(
                    brand_right <= switcher_left + 0.5,
                    "viewport {vw}x{vh} (fullscreen={is_fullscreen}): Shale wordmark ({brand_right}) must not overlap mode switcher ({switcher_left})"
                );
            };

            // Windowed state: inset is honored and sidebar toggle is clickable.
            assert_chrome_clear(window, false);
            assert!(!view.read(cx).state().sidebar_collapsed);
            window.click("toggle-sidebar", cx);
            window.render_frame(cx);
            assert!(view.read(cx).state().sidebar_collapsed);

            // Fullscreen transition: platform fullscreen inset is preserved and toggle stays clickable.
            window.toggle_fullscreen();
            window.refresh();
            window.render_frame(cx);
            assert_chrome_clear(window, true);
            window.click("toggle-sidebar", cx);
            window.render_frame(cx);
            assert!(!view.read(cx).state().sidebar_collapsed);

            // Exit fullscreen: returns cleanly to windowed inset.
            window.toggle_fullscreen();
            window.refresh();
            window.render_frame(cx);
            assert_chrome_clear(window, false);
        })
        .unwrap();
    }
}
