use super::helpers::*;
use super::*;

#[gpui_kit::test]
fn theme_toggle_and_live_zed_theme_json_import(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(cx.theme().is_dark());
        let dark_bg = cx.theme().background;

        window.click("toggle-theme", cx);
        assert!(!cx.theme().is_dark());
        assert!(!view.read(cx).state().is_dark);
        assert_ne!(cx.theme().background, dark_bg);

        window.click("toggle-theme", cx);
        assert!(cx.theme().is_dark());

        let zed_json = r##"{
            "name": "Nord Test",
            "themes": [{
                "name": "Nord Polar",
                "appearance": "dark",
                "style": {
                    "background": "#2e3440ff",
                    "surface.background": "#3b4252ff",
                    "text": "#eceff4ff",
                    "text.muted": "#d8dee9ff",
                    "border": "#4c566aff",
                    "text.accent": "#88c0d0ff"
                }
            }]
        }"##;
        let imported = apply_zed_theme_json(zed_json, cx).expect("parse Zed theme");
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].name, "Nord Polar");
        assert_ne!(cx.theme().background, dark_bg);
        window.render_frame(cx);
    })
    .unwrap();
}

#[gpui_kit::test]
fn compact_density_and_ui_font_scale_zoom_apply_live(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).state().compact_density);
        assert_eq!(f32::from(cx.theme().font_size), 14.0);

        // Open Settings -> General, click 16px font button & compact density switch
        window.click("sidebar-settings", cx);
        window.click("settings-nav-General", cx);
        window.click("font-size-16", cx);
        assert_eq!(f32::from(cx.theme().font_size), 16.0);

        // Zoom In (+5% snapped -> 120% = 16.8px), Zoom Out (-5% -> 115% = 16.1px), Zoom Reset (100% = 14px)
        window.press(&mod_shortcut("="), cx);
        assert!((view.read(cx).state().ui_font_scale - 1.20).abs() < 1e-4);
        assert!((f32::from(cx.theme().font_size) - 16.8).abs() < 0.05);
        window.press(&mod_shortcut("-"), cx);
        assert!((view.read(cx).state().ui_font_scale - 1.15).abs() < 1e-4);
        assert!((f32::from(cx.theme().font_size) - 16.1).abs() < 0.05);
        window.press(&mod_shortcut("0"), cx);
        assert!((view.read(cx).state().ui_font_scale - 1.0).abs() < 1e-4);
        assert_eq!(f32::from(cx.theme().font_size), 14.0);

        // Enable compact density and re-render Chat + Sidebar + Inspector without panic
        view.update(cx, |v, cx| {
            v.state_mut().compact_density = true;
            cx.notify();
        });
        window.click("mode-chat", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().compact_density);
    })
    .unwrap();
}

#[gpui_kit::test]
fn keyboard_presets_6_through_9_and_theme_toggle_shortcuts(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let mut slot_ids = Vec::new();
    for slot in 6..=9u8 {
        let id = shale_core::PresetId::new();
        state.presets.push(shale_core::AssistantPreset {
            id,
            name: format!("Custom Slot {slot}"),
            description: format!("Custom persona for slot {slot}"),
            icon: "bot".into(),
            system_prompt: format!("Respond concisely for slot {slot}"),
            default_provider: Some(ProviderKind::OpenAi),
            default_model: Some(format!("gpt-custom-{slot}")),
            default_params: ModelParams::default(),
            enabled_mcp_servers: Vec::new(),
            hotkey_slot: Some(slot),
        });
        slot_ids.push((slot, id));
    }

    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        for (slot, expected_id) in slot_ids {
            window.press(&mod_shortcut(&slot.to_string()), cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).state().active_preset_id, Some(expected_id));
            assert_eq!(
                view.read(cx).state().active_model_id,
                format!("gpt-custom-{slot}")
            );
            let emitted = commands.lock().unwrap();
            assert!(emitted.iter().any(|c| matches!(
                c,
                AppCommand::SelectPreset { preset_id } if *preset_id == expected_id
            )));
        }

        let initially_dark = view.read(cx).state().is_dark;
        window.press(&mod_shortcut("shift-t"), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().is_dark, !initially_dark);

        window.press(&mod_shortcut("shift-t"), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().is_dark, initially_dark);
    })
    .unwrap();
}

#[gpui_kit::test]
fn custom_controls_expose_focus_handles_for_keyboard_accessibility(cx: &mut TestAppContext) {
    let (handle, view, _commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Titlebar mode switcher, model pill, composer controls, sidebar rows/folders, and thread
        // toggles must all register focus handles (focused() returns Some(bool) rather than None).
        for id in [
            "mode-chat",
            "mode-arena",
            "composer-model-picker",
            "composer-preset-pill",
            "composer-mcp-toggle",
            "sidebar-thread-0",
            "sidebar-folder-0",
            "sidebar-cost-meter",
            "sources-drawer-toggle",
        ] {
            let node = window
                .try_find(id)
                .unwrap_or_else(|| panic!("expected custom control `{id}` to be painted"));
            assert!(
                node.focused().is_some(),
                "expected custom control `{id}` to track a focus handle"
            );
        }

        // Settings cost-period chips must also track focus handles.
        view.update(cx, |v, cx| {
            v.state.settings_tab = SettingsTab::UsageCost;
            v.set_mode(AppMode::Settings, window, cx);
        });
        window.render_frame(cx);
        for id in ["cost-period-7d", "cost-period-30d", "cost-period-All"] {
            let node = window
                .try_find(id)
                .unwrap_or_else(|| panic!("expected cost-period chip `{id}` to be painted"));
            assert!(
                node.focused().is_some(),
                "expected cost-period chip `{id}` to track a focus handle"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_57_send_key_mode_mod_enter_inserts_newline_and_submits_on_mod_enter(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    // Clear pending tool-call approvals so Cmd/Ctrl+Enter submits the composer instead of
    // triggering the pending tool-call approval shortcut.
    if let Some(tree) = state.active_tree.as_mut() {
        let ids: Vec<_> = tree.all_messages().map(|m| m.id).collect();
        for id in ids {
            if let Some(msg) = tree.get_mut(id) {
                for tc in &mut msg.tool_calls {
                    if tc.approval == shale_core::ToolApprovalState::Pending {
                        tc.approval = shale_core::ToolApprovalState::Approved;
                    }
                }
            }
        }
    }
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().send_mode,
            shale_core::SendMode::EnterSends
        );

        // Switch Send-Key mode to ModEnterSends via Settings -> General.
        window.click("sidebar-settings", cx);
        window.click("settings-nav-General", cx);
        window.click("send-mode-mod-enter", cx);
        assert_eq!(
            view.read(cx).state().send_mode,
            shale_core::SendMode::ModEnterSends
        );

        // Return to Chat and verify composer accepts newline on plain Enter and sends on Cmd/Ctrl+Enter.
        window.click("mode-chat", cx);
        window.render_frame(cx);
        let hint = window
            .find("composer-input-wrap")
            .label()
            .expect("composer hint label")
            .to_owned();
        assert!(hint.contains("↵ newline"));
        commands.lock().unwrap().clear();

        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| {
            input.set_value("Line one", window, cx);
            input.focus(window, cx);
        });
        window.render_frame(cx);

        // Plain Enter must NOT send when in ModEnterSends mode and must insert a newline.
        window.press("enter", cx);
        window.render_frame(cx);
        let sent_after_enter = commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::SendMessage { .. }));
        assert!(
            !sent_after_enter,
            "plain Enter must insert a newline instead of sending in ModEnterSends mode"
        );
        assert!(
            composer.read(cx).value().contains('\n'),
            "plain Enter must insert a newline into the composer in ModEnterSends mode"
        );

        // Cmd/Ctrl+Enter MUST submit the prompt.
        window.press(&mod_shortcut("enter"), cx);
        window.render_frame(cx);
        let sent_after_mod_enter = commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::SendMessage { .. }));
        assert!(
            sent_after_mod_enter,
            "Cmd/Ctrl+Enter must submit prompt in ModEnterSends mode"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_57_appearance_high_contrast_typography_zoom_and_reduced_motion(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    // Mark the last assistant message as streaming with live token-rate samples.
    if let Some(tree) = state.active_tree.as_mut() {
        let last_id = tree.conversation().active_leaf;
        if let Some(mid) = last_id
            && let Some(msg) = tree.get_mut(mid)
        {
            msg.status = MessageStatus::Streaming;
        }
    }
    state.token_rate_samples = vec![42.0, 55.0, 61.5];

    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let mut content = None;
    let handle = cx.open_window(size(px(1024.), px(700.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view constructed");

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Zoom shortcuts update state.ui_font_scale (+5% -> 105% = 14.7px), GPUI Theme::font_size, and emit a toast without overflow at 1024x700.
        window.press(&mod_shortcut("="), cx);
        window.render_frame(cx);
        assert!((view.read(cx).state().ui_font_scale - 1.05).abs() < 1e-4);
        assert!((f32::from(cx.theme().font_size) - 14.7).abs() < 0.05);
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|t| t.title == "Zoom" && t.message.contains('%')),
            "ZoomIn should push a non-intrusive zoom toast"
        );

        window.press(&mod_shortcut("-"), cx);
        window.render_frame(cx);
        assert!((f32::from(cx.theme().font_size) - 14.0).abs() < 0.05);

        window.press(&mod_shortcut("0"), cx);
        window.render_frame(cx);
        assert!((view.read(cx).state().ui_font_scale - 1.0).abs() < 1e-4);
        assert!((f32::from(cx.theme().font_size) - 14.0).abs() < 0.05);

        // 2. Open Settings -> Appearance: verify High-Contrast tiles, Typography controls, and Accessibility switches.
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Appearance", cx);
        window.render_frame(cx);

        assert!(window.try_find("settings-typography-card").is_some());
        assert!(window.try_find("settings-typography-preview").is_some());
        assert!(window.try_find("settings-accessibility-card").is_some());
        assert!(window.try_find("prose-size-inc").is_some());
        assert!(window.try_find("code-size-inc").is_some());
        assert!(window.try_find("line-height-inc").is_some());

        // Adjust prose size, code size, and line height live.
        view.update(cx, |v, cx| {
            v.set_prose_size_px(15.0, cx);
            v.set_code_size_px(14.0, cx);
            v.set_line_height(1.60, cx);
        });
        window.render_frame(cx);
        assert!((view.read(cx).state().prose_size_px - 15.0).abs() < 1e-4);
        assert!((view.read(cx).state().code_size_px - 14.0).abs() < 1e-4);
        assert!((view.read(cx).state().line_height - 1.60).abs() < 1e-4);
        assert!((f32::from(cx.theme().font_size) - 15.0).abs() < 0.05);
        assert!((f32::from(cx.theme().mono_font_size) - 14.0).abs() < 0.05);

        // Select Shale High-Contrast Dark and verify high-visibility focus rings activate automatically.
        view.update(cx, |v, cx| {
            v.apply_named_theme(shale_core::ShaleThemeTokens::shale_high_contrast_dark(), cx);
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().active_theme_name,
            "Shale High-Contrast Dark"
        );
        assert!(view.read(cx).focus_ring_high_visibility());

        // Toggle Reduced Motion on and return to Chat: streaming badge switches to reduced-motion static badge.
        view.update(cx, |v, cx| {
            v.set_reduced_motion(true, cx);
        });
        window.click("mode-chat", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().reduced_motion);
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_57_new_window_shortcut_and_pane_cycle_f6(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());
    let opened_windows: Arc<Mutex<Vec<Option<shale_core::ConversationId>>>> =
        Arc::new(Mutex::new(Vec::new()));
    let opened_clone = Arc::clone(&opened_windows);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, _cx| {
            v.set_new_window_callback(Arc::new(move |conv_id| {
                opened_clone.lock().unwrap().push(conv_id);
            }));
        });
        window.render_frame(cx);

        // Cmd/Ctrl+Shift+N opens a new blank workspace window.
        window.press(&mod_shortcut("shift-n"), cx);
        window.render_frame(cx);
        assert_eq!(opened_windows.lock().unwrap().as_slice(), &[None]);

        // Open active conversation in a new window directly via ShaleRootView::open_new_window.
        let active_id = view.read(cx).state().active_conversation_id();
        assert!(active_id.is_some());
        view.update(cx, |v, cx| {
            v.open_new_window(active_id, cx);
        });
        assert_eq!(
            opened_windows.lock().unwrap().as_slice(),
            &[None, active_id]
        );

        // F6 and Shift+F6 cycle focus across major workspace regions cleanly without panicking.
        window.press("f6", cx);
        window.render_frame(cx);
        window.press("f6", cx);
        window.render_frame(cx);
        window.press("shift-f6", cx);
        window.render_frame(cx);
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_57_zoom_5_percent_focus_rings_and_markdown_typography_wiring(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. ZoomIn steps by 5% all the way to 140%, and ZoomOut from 140% lands on 135%.
        view.update(cx, |v, cx| {
            v.set_ui_font_scale(1.0, cx);
        });
        for expected in [105u32, 110, 115, 120, 125, 130, 135, 140] {
            view.update(cx, |v, cx| {
                v.step_ui_font_scale(0.05, cx);
            });
            let pct = (view.read(cx).state().ui_font_scale * 100.0).round() as u32;
            assert_eq!(pct, expected);
        }
        view.update(cx, |v, cx| {
            v.step_ui_font_scale(-0.05, cx);
        });
        assert_eq!(
            (view.read(cx).state().ui_font_scale * 100.0).round() as u32,
            135
        );
        view.update(cx, |v, cx| {
            v.set_ui_font_scale(1.0, cx);
        });

        // 2. Always-Visible Focus Rings propagates to ShalePalette::from_app and focus_ring_shadow.
        let p_default = shale_ui::ShalePalette::from_app(cx);
        assert!(!p_default.always_visible_focus_rings);
        assert!(!p_default.high_visibility_focus_ring);
        assert!(shale_ui::focus_ring_shadow(p_default)[0].color.a < 0.5);

        view.update(cx, |v, cx| {
            v.set_always_visible_focus_rings(true, cx);
        });
        window.render_frame(cx);
        let p_always = shale_ui::ShalePalette::from_app(cx);
        assert!(p_always.always_visible_focus_rings);
        assert!(p_always.high_visibility_focus_ring);
        assert!(shale_ui::focus_ring_shadow(p_always)[0].color.a >= 0.85);

        // High-Contrast theme also activates high-visibility focus rings even when always_visible is off.
        view.update(cx, |v, cx| {
            v.set_always_visible_focus_rings(false, cx);
            let hc = shale_ui::builtin_all_themes()
                .into_iter()
                .find(|t| t.name == "Shale High-Contrast Dark")
                .expect("Shale High-Contrast Dark must be present in builtin_all_themes");
            v.apply_named_theme(hc, cx);
        });
        window.render_frame(cx);
        let p_hc = shale_ui::ShalePalette::from_app(cx);
        assert!(!p_hc.always_visible_focus_rings);
        assert!(p_hc.high_visibility_focus_ring);
        assert!(shale_ui::focus_ring_shadow(p_hc)[0].color.a >= 0.85);

        // 3. Updating prose_size_px and line_height renders thread messages cleanly with typography style.
        view.update(cx, |v, cx| {
            v.set_prose_size_px(18.0, cx);
            v.set_line_height(1.80, cx);
        });
        window.render_frame(cx);
        assert!((view.read(cx).state().prose_size_px - 18.0).abs() < 1e-6);
        assert!((view.read(cx).state().line_height - 1.80).abs() < 1e-6);
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_351_theme_mono_and_prose_fonts_stay_resolved_across_switches_and_diffs(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Toggle Arena diff mode so both markdown code blocks and Myers diff rows render.
        if window.try_find("arena-diff-toggle").is_some() {
            window.click("arena-diff-toggle", cx);
            window.render_frame(cx);
        }

        let initial_mono = cx.theme().mono_font_family.clone();
        let initial_sans = cx.theme().font_family.clone();
        assert!(!initial_mono.is_empty());
        assert!(!initial_sans.is_empty());
        assert_ne!(initial_mono.as_ref(), "Helvetica");
        assert_eq!(
            gpui_kit::base::Theme::global(cx).tokens.typography.mono,
            initial_mono
        );
        assert_eq!(
            gpui_kit::base::Theme::global(cx).tokens.typography.sans,
            initial_sans
        );

        // Applying a custom theme with a missing mono/prose font resolves to fallbacks
        // and propagates to both Theme and Base typography tokens.
        let mut missing_font_theme = shale_ui::shale_light_tokens();
        missing_font_theme.typography.mono_font = "Nonexistent Monospace Family".into();
        missing_font_theme.typography.sans_font = "Nonexistent Prose Family".into();
        view.update(cx, |v, cx| {
            v.apply_named_theme(missing_font_theme, cx);
        });
        window.render_frame(cx);

        assert_ne!(
            cx.theme().mono_font_family.as_ref(),
            "Nonexistent Monospace Family"
        );
        assert_ne!(cx.theme().mono_font_family.as_ref(), "Helvetica");
        assert_ne!(cx.theme().font_family.as_ref(), "Nonexistent Prose Family");
        assert_eq!(
            gpui_kit::base::Theme::global(cx).tokens.typography.mono,
            cx.theme().mono_font_family
        );
        assert_eq!(
            gpui_kit::base::Theme::global(cx).tokens.typography.sans,
            cx.theme().font_family
        );
    })
    .unwrap();
}

fn assert_all_controls_have_distinct_names(
    controls: &[gpui_kit::test::ElementSnapshot],
    expected_role: gpui_kit::Role,
    context: &str,
) {
    let mut seen = std::collections::HashSet::new();
    for control in controls {
        assert_eq!(
            control.role(),
            Some(expected_role),
            "{context}: expected role {expected_role:?} for {:?}",
            control.path()
        );
        let label = control
            .label()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| {
                panic!(
                    "{context}: control {:?} with role {expected_role:?} is missing an accessible name",
                    control.path()
                )
            });
        assert!(
            seen.insert(label.to_owned()),
            "{context}: duplicate accessible name {label:?} on {:?}",
            control.path()
        );
    }
}

#[gpui_kit::test]
fn issue_365_settings_switches_expose_accessible_names_and_keyboard_state(cx: &mut TestAppContext) {
    use gpui_kit::test::TestQueryExt as _;

    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Open Settings -> General and verify every rendered switch has a distinct,
        // non-empty accessible name and exposes its current toggled state.
        window.click("sidebar-settings", cx);
        window.click("settings-nav-General", cx);
        window.render_frame(cx);

        let general_switches = window.find_all_by_role(gpui_kit::Role::Switch);
        assert_eq!(
            general_switches.len(),
            3,
            "expected all 3 Settings -> General switches to be observed"
        );
        assert_all_controls_have_distinct_names(
            &general_switches,
            gpui_kit::Role::Switch,
            "Settings -> General",
        );

        let expected_general = [
            (
                "general-compact-density",
                "Compact row density",
                view.read(cx).state().compact_density,
            ),
            (
                "general-perf-chip",
                "Show live performance chip in title bar",
                view.read(cx).state().show_perf_chip,
            ),
            (
                "general-show-timestamps",
                "Show message timestamps",
                view.read(cx).state().show_timestamps,
            ),
        ];

        for (id, expected_label, expected_checked) in expected_general {
            let by_id = window.find(id);
            assert_eq!(by_id.role(), Some(gpui_kit::Role::Switch));
            assert_eq!(by_id.label(), Some(expected_label));
            assert_eq!(by_id.checked(), Some(expected_checked));

            let by_label = window.find_by_label(expected_label);
            assert_eq!(by_label.path(), by_id.path());
            assert_eq!(by_label.checked(), Some(expected_checked));
        }

        // Verify keyboard toggling updates both model state and the accessibility tree.
        let initial_compact = view.read(cx).state().compact_density;
        window.click("general-compact-density", cx);
        assert_eq!(view.read(cx).state().compact_density, !initial_compact);
        assert_eq!(
            window.find_by_label("Compact row density").checked(),
            Some(!initial_compact)
        );
        window.press("space", cx);
        assert_eq!(view.read(cx).state().compact_density, initial_compact);
        assert_eq!(
            window.find_by_label("Compact row density").checked(),
            Some(initial_compact)
        );
        window.press("enter", cx);
        assert_eq!(view.read(cx).state().compact_density, !initial_compact);
        assert_eq!(
            window.find_by_label("Compact row density").checked(),
            Some(!initial_compact)
        );

        // Toggle remaining General switches via keyboard and confirm accessibility state updates.
        let initial_perf = view.read(cx).state().show_perf_chip;
        window.click("general-perf-chip", cx);
        assert_eq!(
            window
                .find_by_label("Show live performance chip in title bar")
                .checked(),
            Some(!initial_perf)
        );
        window.press("space", cx);
        assert_eq!(view.read(cx).state().show_perf_chip, initial_perf);
        assert_eq!(
            window
                .find_by_label("Show live performance chip in title bar")
                .checked(),
            Some(initial_perf)
        );

        let initial_timestamps = view.read(cx).state().show_timestamps;
        window.click("general-show-timestamps", cx);
        assert_eq!(
            window.find_by_label("Show message timestamps").checked(),
            Some(!initial_timestamps)
        );
        window.press("space", cx);
        assert_eq!(view.read(cx).state().show_timestamps, initial_timestamps);
        assert_eq!(
            window.find_by_label("Show message timestamps").checked(),
            Some(initial_timestamps)
        );

        // 2. Audit switches on every Settings tab so no unlabeled switch slips through. The match
        // is exhaustive, so a new tab must state how many switches it is expected to show.
        for &tab in SettingsTab::ALL {
            let min_switches = match tab {
                SettingsTab::General => 3,
                SettingsTab::Appearance | SettingsTab::Data => 2,
                SettingsTab::Mcp
                | SettingsTab::Prompts
                | SettingsTab::Keybindings
                | SettingsTab::UsageCost => 1,
                SettingsTab::Providers | SettingsTab::Presets => 0,
            };
            view.update(cx, |v, cx| {
                v.state.settings_tab = tab;
                cx.notify();
            });
            window.render_frame(cx);
            let switches = window.find_all_by_role(gpui_kit::Role::Switch);
            assert!(
                switches.len() >= min_switches,
                "expected at least {min_switches} switches on Settings::{tab:?}, got {}",
                switches.len()
            );
            assert_all_controls_have_distinct_names(
                &switches,
                gpui_kit::Role::Switch,
                &format!("Settings::{tab:?}"),
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_365_inspector_sliders_and_switches_expose_accessible_names_and_keyboard_values(
    cx: &mut TestAppContext,
) {
    use gpui_kit::test::TestQueryExt as _;

    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Every inspector parameter slider must expose a distinct, non-empty accessible name,
        // Slider role, and numeric value matching its model state.
        let sliders = window.find_all_by_role(gpui_kit::Role::Slider);
        assert_eq!(
            sliders.len(),
            2,
            "expected Temperature and Top-p sliders in inspector"
        );
        assert_all_controls_have_distinct_names(
            &sliders,
            gpui_kit::Role::Slider,
            "Chat Inspector",
        );

        let temp_entity_id = view.read(cx).temp_slider().entity_id();
        let top_p_entity_id = view.read(cx).top_p_slider().entity_id();

        let temp_before = view.read(cx).temp_slider().read(cx).value().end() as f64;
        let top_p_before = view.read(cx).top_p_slider().read(cx).value().end() as f64;

        let temp_snap = window.find(("slider", temp_entity_id));
        assert_eq!(temp_snap.role(), Some(gpui_kit::Role::Slider));
        assert_eq!(temp_snap.label(), Some("Temperature"));
        assert!(
            (temp_snap
                .numeric_value()
                .expect("Temperature numeric value")
                - temp_before)
                .abs()
                < 1e-4
        );
        assert_eq!(window.find_by_label("Temperature").path(), temp_snap.path());

        let top_p_snap = window.find(("slider", top_p_entity_id));
        assert_eq!(top_p_snap.role(), Some(gpui_kit::Role::Slider));
        assert_eq!(top_p_snap.label(), Some("Top-p"));
        assert!(
            (top_p_snap.numeric_value().expect("Top-p numeric value") - top_p_before).abs() < 1e-4
        );
        assert_eq!(window.find_by_label("Top-p").path(), top_p_snap.path());

        // 2. Tab-focus each slider and step it with arrow keys; verify both the model value and
        // the accessibility tree's numeric value update.
        let focus_slider_by_label = |label: &str, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            for _ in 0..200 {
                window.focus_next(cx);
                window.render_frame(cx);
                if window.find_by_label(label).focused() == Some(true) {
                    return;
                }
            }
            panic!("could not reach slider {label:?} via keyboard focus traversal");
        };

        focus_slider_by_label("Temperature", window, cx);
        window.press("right", cx);
        let temp_after_inc = view.read(cx).temp_slider().read(cx).value().end() as f64;
        assert!(
            (temp_after_inc - (temp_before + 0.05)).abs() < 1e-3,
            "expected Temperature to step +0.05 from {temp_before} via Right arrow, got {temp_after_inc}"
        );
        let temp_a11y_after_inc = window
            .find_by_label("Temperature")
            .numeric_value()
            .expect("updated Temperature numeric value");
        assert!((temp_a11y_after_inc - temp_after_inc).abs() < 1e-4);

        window.press("left", cx);
        let temp_after_dec = view.read(cx).temp_slider().read(cx).value().end() as f64;
        assert!((temp_after_dec - temp_before).abs() < 1e-3);
        assert!(
            (window
                .find_by_label("Temperature")
                .numeric_value()
                .expect("restored Temperature numeric value")
                - temp_after_dec)
                .abs()
                < 1e-4
        );

        focus_slider_by_label("Top-p", window, cx);
        window.press("left", cx);
        let top_p_after_dec = view.read(cx).top_p_slider().read(cx).value().end() as f64;
        assert!(
            (top_p_after_dec - (top_p_before - 0.01)).abs() < 1e-3,
            "expected Top-p to step -0.01 from {top_p_before} via Left arrow, got {top_p_after_dec}"
        );
        let top_p_a11y_after_dec = window
            .find_by_label("Top-p")
            .numeric_value()
            .expect("updated Top-p numeric value");
        assert!((top_p_a11y_after_dec - top_p_after_dec).abs() < 1e-4);

        // 3. Every Switch rendered in the Chat + Inspector view (including knowledge folder and
        // MCP server switches) must also have a distinct, non-empty accessible name.
        let inspector_switches = window.find_all_by_role(gpui_kit::Role::Switch);
        assert!(
            !inspector_switches.is_empty(),
            "expected inspector knowledge/MCP switches to be rendered"
        );
        assert_all_controls_have_distinct_names(
            &inspector_switches,
            gpui_kit::Role::Switch,
            "Chat + Inspector",
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_365_same_named_folders_and_servers_show_and_announce_distinct_names(
    cx: &mut TestAppContext,
) {
    use gpui_kit::test::TestQueryExt as _;

    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    let docs = state.knowledge_folders[0].clone();
    // The engine sends canonical absolute roots, which the Inspector must not reveal.
    for path in ["/home/alice/work/notes", "/home/alice/personal/notes"] {
        let mut folder = docs.clone();
        folder.id = path.into();
        folder.name = "notes".into();
        folder.path = path.into();
        state.knowledge_folders.push(folder);
    }
    let first_server = state.mcp_servers[0].clone();
    state.mcp_servers.truncate(1);
    for id in ["memory", "memory-2"] {
        let mut server = first_server.clone();
        server.0.id = id.into();
        server.0.name = "Memory".into();
        state.mcp_servers.push(server);
    }
    let (handle, view, _) = mount_window(cx, state);

    let folders = ["docs", "notes (work)", "notes (personal)"];
    let servers = ["filesystem", "Memory (1)", "Memory (2)"];
    cx.update_window(handle.into(), |_, window, cx| {
        for (tab, switch_id, prefix, names) in [
            (
                None,
                "inspector-knowledge-switch",
                "Enable knowledge folder",
                folders,
            ),
            (None, "inspector-mcp-switch", "Enable MCP server", servers),
            (
                Some(SettingsTab::Data),
                "settings-knowledge-toggle",
                "Enable knowledge folder",
                folders,
            ),
            (
                Some(SettingsTab::Mcp),
                "settings-mcp-switch",
                "Enable MCP server",
                servers,
            ),
        ] {
            window.render_frame(cx);
            if let Some(tab) = tab {
                if window.try_find("settings-nav-General").is_none() {
                    window.click("sidebar-settings", cx);
                }
                view.update(cx, |v, cx| {
                    v.state.settings_tab = tab;
                    cx.notify();
                });
                window.render_frame(cx);
            }

            let painted: Vec<String> = gpui_kit::base::test_support::texts(window)
                .iter()
                .map(|text| text.text().trim_end_matches('/').to_owned())
                .collect();
            for (idx, name) in names.into_iter().enumerate() {
                assert_eq!(
                    window.find((switch_id, idx)).label(),
                    Some(format!("{prefix} {name}").as_str()),
                    "{switch_id} {idx}"
                );
                assert!(
                    painted.iter().any(|text| text == name),
                    "{switch_id} {idx}: {name:?} is announced but not shown in {painted:?}"
                );
            }
            let switches = window.find_all_by_role(gpui_kit::Role::Switch);
            assert_all_controls_have_distinct_names(&switches, gpui_kit::Role::Switch, switch_id);
            for switch in &switches {
                let label = switch.label().unwrap_or_default();
                assert!(
                    !label.contains("alice"),
                    "{switch_id}: {label:?} reveals the full path"
                );
            }
        }
    })
    .unwrap();
}
