use super::helpers::*;
use super::*;
use gpui_kit::component::Colorize as _;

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
            default_instance: None,
            default_model: Some(format!("gpt-custom-{slot}")),
            default_params: ModelParams::default(),
            enabled_mcp_servers: Vec::new(),
            fallback: Vec::new(),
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
        for id in [
            "cost-period-7d",
            "cost-period-30d",
            "cost-period-Month",
            "cost-period-All",
        ] {
            let node = window
                .try_find(id)
                .unwrap_or_else(|| panic!("expected cost-period chip `{id}` to be painted"));
            assert!(
                node.focused().is_some(),
                "expected cost-period chip `{id}` to track a focus handle"
            );
        }

        // Tab reaches every Settings section, and Enter / Space open it.
        for (tab, key) in SettingsTab::ALL
            .iter()
            .zip(["enter", "space"].into_iter().cycle())
        {
            let id: &'static str = match tab {
                SettingsTab::General => "settings-nav-General",
                SettingsTab::Providers => "settings-nav-Providers",
                SettingsTab::Mcp => "settings-nav-MCP Servers",
                SettingsTab::Appearance => "settings-nav-Appearance",
                SettingsTab::Presets => "settings-nav-Presets",
                SettingsTab::Prompts => "settings-nav-Prompts",
                SettingsTab::Keybindings => "settings-nav-Keybindings",
                SettingsTab::UsageCost => "settings-nav-Usage & Cost",
                SettingsTab::Data => "settings-nav-Data",
            };
            tab_to(id, window, cx);
            window.press(key, cx);
            assert_eq!(view.read(cx).state().settings_tab, *tab);
        }

        // Arrow keys move through the sections and wrap at both ends.
        window.press("down", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::General);
        assert_eq!(window.find("settings-nav-General").focused(), Some(true));
        window.press("up", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Data);
        window.press("up", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::UsageCost);

        // Provider quick-add cards activate from the keyboard.
        tab_to("settings-nav-Providers", window, cx);
        window.press("enter", cx);
        let providers_before = view.read(cx).state().providers.len();
        tab_to("provider-preset-groq", window, cx);
        window.press("enter", cx);
        assert_eq!(view.read(cx).state().providers.len(), providers_before + 1);

        // Arena column model chips open the picker for their own column.
        view.update(cx, |v, cx| {
            if let Some(session) = v.state_mut().arena_session.as_mut() {
                for column in &mut session.columns {
                    column.status = MessageStatus::Complete;
                }
            }
            v.set_mode(AppMode::Arena, window, cx);
        });
        assert!(view.read(cx).state().arena_session.is_some());
        tab_to("arena-col-model-1", window, cx);
        window.press("enter", cx);
        assert_eq!(
            view.read(cx).state().model_picker_target,
            Some(shale_ui::state::ModelPickerTarget::ArenaSlot(1))
        );

        // Selecting a model returns focus to the chip.
        window.press("down", cx);
        window.press("enter", cx);
        assert!(view.read(cx).state().model_picker_target.is_none());
        assert_eq!(window.find("arena-col-model-1").focused(), Some(true));
    })
    .unwrap();
}

#[gpui_kit::test]
fn reasoning_effort_segments_work_from_the_keyboard(cx: &mut TestAppContext) {
    use shale_core::ReasoningEffort;

    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    state.model_params.reasoning_effort = None;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        tab_to("effort-Med", window, cx);
        window.press("space", cx);
        let effort = |cx: &gpui_kit::App| view.read(cx).state().model_params.reasoning_effort;
        assert_eq!(effort(cx), Some(ReasoningEffort::Medium));

        window.press("right", cx);
        assert_eq!(effort(cx), Some(ReasoningEffort::High));
        assert_eq!(window.find("effort-High").focused(), Some(true));
        window.press("right", cx);
        assert_eq!(effort(cx), None);
        window.press("left", cx);
        assert_eq!(effort(cx), Some(ReasoningEffort::High));
    })
    .unwrap();
}

#[gpui_kit::test]
fn artifact_selector_and_rows_work_from_the_keyboard(cx: &mut TestAppContext) {
    let mut tree = ConversationTree::new(Conversation::new("Two artifacts"));
    let conv_id = tree.conversation().id;
    let user = tree
        .insert_message(Message::user(conv_id, None, "Write two files"))
        .expect("insert user message");
    let assistant = tree.insert_message(Message::assistant(
        conv_id,
        Some(user),
        ProviderKind::Anthropic,
        "claude-sonnet-4-6",
        "```rust:a.rs\nfn a() {\n    let x = 1;\n}\n```\n\n```rust:b.rs\nfn b() {\n    let y = 2;\n}\n```",
        MessageStatus::Complete,
    ))
    .expect("insert assistant message");
    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.open_artifact_by_id("file:a.rs".to_owned(), None, None, window, cx);
        });
        window.render_frame(cx);
        tab_to("artifact-pane-selector", window, cx);
        window.press("enter", cx);
        assert!(view.read(cx).state().artifact_pane.dropdown_open);

        let other_row = view
            .read(cx)
            .state()
            .branch_artifacts()
            .iter()
            .position(|history| history.id == "file:b.rs")
            .expect("second artifact is listed");
        let row_id = ["artifact-dropdown-item-0", "artifact-dropdown-item-1"][other_row];
        tab_to(row_id, window, cx);
        window.press("enter", cx);
        let pane = &view.read(cx).state().artifact_pane;
        assert!(!pane.dropdown_open);
        assert_eq!(pane.selected_artifact_id.as_deref(), Some("file:b.rs"));
        assert_eq!(window.find("artifact-pane-selector").focused(), Some(true));

        // Esc in the open list closes only the list and returns to the selector.
        window.press("enter", cx);
        assert!(view.read(cx).state().artifact_pane.dropdown_open);
        tab_to(row_id, window, cx);
        window.press("escape", cx);
        let pane = &view.read(cx).state().artifact_pane;
        assert!(pane.open && !pane.dropdown_open);
        assert_eq!(window.find("artifact-pane-selector").focused(), Some(true));

        // The view mode buttons and the pill under the message are reachable too.
        tab_to_implicit("artifact-mode-code", window, cx);
        view.update(cx, |v, cx| v.close_artifact_pane(cx));
        let pill_id = format!("artifact-pill-{}-0", assistant.as_uuid());
        tab_to_implicit(gpui_kit::SharedString::from(pill_id), window, cx);
        window.press("enter", cx);
        assert!(view.read(cx).state().artifact_pane.open);
    })
    .unwrap();
}

#[gpui_kit::test]
fn attachment_preview_close_works_from_the_keyboard(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-att-0", cx);
        assert!(view.read(cx).state().preview_attachment_id.is_some());

        tab_to("composer-att-preview-close", window, cx);
        window.press("enter", cx);
        assert!(view.read(cx).state().preview_attachment_id.is_none());
        assert_eq!(window.find("composer-att-0").focused(), Some(true));
        assert_eq!(window.find("remove-att-0").focused(), Some(false));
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
fn issue_404_danger_colors_follow_theme_error_and_meet_contrast(cx: &mut TestAppContext) {
    let (handle, _, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, _, cx| {
        for tokens in shale_ui::builtin_all_themes() {
            shale_ui::apply_shale_theme(&tokens, cx);
            let name = &tokens.name;
            let target = if shale_ui::is_high_contrast_theme_name(name) {
                7.0
            } else {
                4.5
            };
            let theme = cx.theme();

            // Buttons paint their background from `tokens`, so check that it was updated too.
            assert_eq!(
                gpui_kit::Background::from(theme.tokens.button_danger),
                gpui_kit::Background::from(theme.button_danger),
                "{name}: button_danger token is stale"
            );

            let label = shale_ui::hsla_to_core_rgba(theme.button_danger_foreground);
            for (state, fill) in [
                ("normal", theme.button_danger),
                ("hover", theme.button_danger_hover),
                ("active", theme.button_danger_active),
            ] {
                let fill = shale_ui::hsla_to_core_rgba(fill);
                assert_eq!(
                    (fill.r, fill.g, fill.b),
                    (tokens.error.r, tokens.error.g, tokens.error.b),
                    "{name}: {state} danger fill must be a tint of the theme's error color"
                );
                for surface in [tokens.background, tokens.surface, tokens.elevated_surface] {
                    let ratio = label.contrast_ratio(fill.composite_over(surface));
                    assert!(
                        ratio >= target,
                        "{name}: {state} danger button label is {ratio:.2}:1 on {surface}"
                    );
                }
            }

            let ink = shale_ui::hsla_to_core_rgba(theme.danger_foreground);
            for fill in [theme.danger, theme.danger_active] {
                let ratio = ink.contrast_ratio(shale_ui::hsla_to_core_rgba(fill));
                assert!(
                    ratio >= target,
                    "{name}: danger_foreground is {ratio:.2}:1 on danger"
                );
            }
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_404_imported_zed_error_color_reaches_danger_buttons(cx: &mut TestAppContext) {
    let (handle, _, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, _, cx| {
        let zed_json = r##"{
            "name": "Magenta",
            "themes": [{
                "name": "Magenta Errors",
                "appearance": "dark",
                "style": { "background": "#101014ff", "error": "#ff40c0e0" }
            }]
        }"##;
        apply_zed_theme_json(zed_json, cx).expect("parse Zed theme");

        let theme = cx.theme();
        // The translucent error color is flattened over the background before it is used.
        let danger = shale_ui::hsla_to_core_rgba(theme.danger);
        assert_eq!(danger.to_hex(), "#e23aab");
        let fill = shale_ui::hsla_to_core_rgba(theme.button_danger);
        assert_eq!((fill.r, fill.g, fill.b), (danger.r, danger.g, danger.b));
        let backdrop = fill.composite_over(shale_ui::hsla_to_core_rgba(theme.background));
        assert!(
            shale_ui::hsla_to_core_rgba(theme.button_danger_foreground).contrast_ratio(backdrop)
                >= 4.5
        );
        assert!(shale_ui::hsla_to_core_rgba(theme.danger_foreground).contrast_ratio(danger) >= 4.5);
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_497_default_focus_ring_has_3_to_1_contrast_in_every_theme(cx: &mut TestAppContext) {
    let (handle, _, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, _, cx| {
        for tokens in shale_ui::builtin_all_themes() {
            shale_ui::apply_shale_theme(&tokens, cx);
            let palette = shale_ui::ShalePalette::from_app(cx);
            let ring = &shale_ui::focus_ring_shadow_for(palette, false)[0];
            assert_eq!(ring.spread_radius, gpui_kit::px(2.0));

            // Controls without an opaque background use the inset ring. An outer shadow would be
            // painted behind their content too. Many of them have an accent-tinted fill.
            let inset_rings = shale_ui::focus_ring_inset_shadow(palette);
            assert!(inset_rings.iter().all(|shadow| shadow.inset));
            let inset_color = shale_ui::hsla_to_core_rgba(inset_rings[0].color);
            let tint = shale_ui::hsla_to_core_rgba(palette.primary.opacity(0.14));
            for surface in [tokens.background, tokens.surface, tokens.elevated_surface] {
                for fill in [surface, tint.composite_over(surface)] {
                    let ratio = inset_color.contrast_ratio(fill);
                    assert!(
                        ratio >= 3.0,
                        "{}: inset focus ring is {ratio:.2}:1 on {fill}",
                        tokens.name
                    );
                }
            }

            let ring_color = shale_ui::hsla_to_core_rgba(ring.color);
            for surface in [tokens.background, tokens.surface, tokens.elevated_surface] {
                let ratio = ring_color.composite_over(surface).contrast_ratio(surface);
                assert!(
                    ratio >= 3.0,
                    "{}: default focus ring is {ratio:.2}:1 on {surface}",
                    tokens.name
                );
            }
        }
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
        // The default ring is nearly opaque so that it reaches 3:1 (issue #497).
        assert!(shale_ui::focus_ring_shadow(p_default)[0].color.a >= 0.85);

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

/// Renders a Markdown table inside a `Root` window with Shale's real theme and
/// `build_markdown_style_with_typography` at `(prose_size_px, ui_font_scale)` and returns
/// `(row_heights_px, max_row_width_px)` measured from the painted cell quads.
fn measure_markdown_table_layout(
    cx: &mut TestAppContext,
    markdown: &str,
    container_width: f32,
    prose_size_px: f32,
    ui_font_scale: f32,
) -> (Vec<f32>, f32) {
    use gpui_kit::component::text::TextView;
    use gpui_kit::{
        Context, IntoElement, ParentElement as _, Render, Styled as _, Window, div, rgb,
    };

    const SENTINEL_CELL_BG: u32 = 0x13_89_5B;

    struct TableHarness {
        markdown: gpui_kit::SharedString,
        container_width: f32,
        prose_size_px: f32,
    }

    impl Render for TableHarness {
        #[expect(
            clippy::disallowed_methods,
            reason = "only the table layout is measured, and the text is fixed"
        )]
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = shale_ui::ShalePalette::from_app(cx);
            let mut style = shale_ui::views::thread::build_markdown_style_with_typography(
                p,
                self.prose_size_px,
                1.55,
                shale_ui::UiFontScale::from_app(cx),
            );
            style.table_cell = style.table_cell.bg(rgb(SENTINEL_CELL_BG));
            div().w(px(self.container_width)).child(
                TextView::markdown("issue-354-table", self.markdown.clone())
                    .style(style)
                    .selectable(true),
            )
        }
    }

    cx.update(|cx| {
        gpui_kit::init(cx);
        let dark = shale_ui::shale_dark_tokens();
        shale_ui::apply_shale_theme_with_typography(&dark, ui_font_scale, prose_size_px, 13.0, cx);
    });

    let md: gpui_kit::SharedString = markdown.to_owned().into();
    let handle = cx.open_window(size(px(900.), px(600.)), |window, cx| {
        let view = cx.new(|_| TableHarness {
            markdown: md,
            container_width,
            prose_size_px,
        });
        Root::new(view, window, cx)
    });

    // Two frames ensure Root::render sets window.rem_size(theme.font_size) and TextView
    // settles its async/cached Markdown table layout.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
        let sentinel: gpui_kit::Background = rgb(SENTINEL_CELL_BG).into();
        let mut cell_bounds: Vec<_> = window
            .painted_quads()
            .into_iter()
            .filter(|quad| quad.background == sentinel)
            .map(|quad| quad.bounds)
            .collect();
        let scale_factor = window.scale_factor();
        cell_bounds.sort_by(|a, b| {
            a.origin
                .y
                .0
                .total_cmp(&b.origin.y.0)
                .then_with(|| a.origin.x.0.total_cmp(&b.origin.x.0))
        });

        let mut rows: Vec<(f32, f32, f32, f32)> = Vec::new();
        for b in cell_bounds {
            let y = b.origin.y.0 / scale_factor;
            let h = b.size.height.0 / scale_factor;
            let left = b.origin.x.0 / scale_factor;
            let right = left + b.size.width.0 / scale_factor;
            if let Some(last) = rows.last_mut()
                && (last.0 - y).abs() < 1.0
            {
                last.1 = last.1.max(h);
                last.2 = last.2.min(left);
                last.3 = last.3.max(right);
            } else {
                rows.push((y, h, left, right));
            }
        }

        let row_heights = rows.iter().map(|r| r.1).collect::<Vec<_>>();
        let max_row_width = rows.iter().map(|r| r.3 - r.2).fold(0.0_f32, f32::max);
        (row_heights, max_row_width)
    })
    .unwrap()
}

#[gpui_kit::test]
fn issue_354_markdown_tables_preserve_short_words_and_numbers_at_140_scale(
    cx: &mut TestAppContext,
) {
    // Exact metrics table from `benchmark_10k_state()` turn #9999.
    let metrics_table = "\
| Metric | Value | Budget | Status |
| --- | --- | --- | --- |
| Frame p50 | 2.1 ms | 8.3 ms | Pass |
| RSS | 39 MB | 50 MB | Pass |
| Row | #9999 | 10,000 | Active |";

    let single_line_ref = "\
| a | b | c | d |
| --- | --- | --- | --- |
| x | y | z | w |";

    // Test at 100%, 140% (default 14px prose -> 19.6px rem), and 140% with max 20px prose (28px rem)
    // inside a 600px chat column (matching 900x600 window with sidebar open).
    for (prose_px, scale) in [(14.0_f32, 1.0_f32), (14.0, 1.4), (20.0, 1.4)] {
        let (ref_heights, _) =
            measure_markdown_table_layout(cx, single_line_ref, 600.0, prose_px, scale);
        assert_eq!(ref_heights.len(), 2, "reference table must render 2 rows");
        let single_line_h = ref_heights[0];

        let (metrics_heights, _) =
            measure_markdown_table_layout(cx, metrics_table, 600.0, prose_px, scale);
        assert_eq!(
            metrics_heights.len(),
            4,
            "metrics table must render 4 rows at prose={prose_px}, scale={scale}"
        );
        for (row_ix, &h) in metrics_heights.iter().enumerate() {
            assert!(
                (h - single_line_h).abs() <= 1.0,
                "row {row_ix} wrapped unexpectedly at prose={prose_px}, scale={scale}: \
                 got height {h:.1}px vs single-line {single_line_h:.1}px (all rows: {metrics_heights:?})"
            );
        }
    }

    // Mixed short values and long prose together at both 100% and 140% scale:
    // short cells stay intact on a single line while the prose cell wraps cleanly.
    let mixed_table = "\
| Metric | Value | Budget | Notes |
| --- | --- | --- | --- |
| Frame p50 | 2.1 ms | 8.3 ms | Virtualized SumTree rendering keeps frame times stable across ten thousand variable height conversation turns without squeezing adjacent metric columns. |
| Row | #9999 | 10,000 | Active |";

    for scale in [1.0_f32, 1.4_f32] {
        let (ref_heights, _) =
            measure_markdown_table_layout(cx, single_line_ref, 600.0, 14.0, scale);
        let single_line_h = ref_heights[0];

        let (mixed_heights, _) = measure_markdown_table_layout(cx, mixed_table, 600.0, 14.0, scale);
        assert_eq!(mixed_heights.len(), 3);
        assert!(
            (mixed_heights[0] - single_line_h).abs() <= 1.0,
            "header row wrapped at scale={scale}: {mixed_heights:?} vs {single_line_h:.1}px"
        );
        assert!(
            mixed_heights[1] > single_line_h + 10.0,
            "long prose row should wrap across multiple lines at scale={scale}: {mixed_heights:?}"
        );
        assert!(
            (mixed_heights[2] - single_line_h).abs() <= 1.0,
            "short metric row (#9999 / 10,000 / Active) wrapped alongside prose column at scale={scale}: \
             got {:.1}px vs single-line {single_line_h:.1}px",
            mixed_heights[2]
        );
    }

    // Genuine horizontal overflow: many short metric columns at 140% inside a narrow 500px column
    // stay single-line and expand the scrollable row track beyond the viewport instead of
    // splitting numbers mid-digit.
    let wide_metrics_table = "\
| Metric | Value | Budget | P95 | P99 | Row | Status |
| --- | --- | --- | --- | --- | --- | --- |
| Frame | 2.1 ms | 8.3 ms | 4.2 ms | 6.8 ms | #9999 | Active |
| Memory | 39 MB | 50 MB | 44 MB | 48 MB | 10,000 | Pass |";

    let (ref_heights_140, _) = measure_markdown_table_layout(cx, single_line_ref, 500.0, 14.0, 1.4);
    let single_line_140 = ref_heights_140[0];
    let (wide_heights, wide_row_width) =
        measure_markdown_table_layout(cx, wide_metrics_table, 500.0, 14.0, 1.4);
    assert_eq!(wide_heights.len(), 3);
    for (row_ix, &h) in wide_heights.iter().enumerate() {
        assert!(
            (h - single_line_140).abs() <= 1.0,
            "overflowing metric row {row_ix} split instead of scrolling horizontally: \
             got {h:.1}px vs single-line {single_line_140:.1}px"
        );
    }
    assert!(
        wide_row_width > 500.0,
        "wide metrics table should exceed 500px viewport for horizontal scrolling, got {wide_row_width:.1}px"
    );

    // Inline code and bold formatted short values/identifiers stay intact at 140% scale.
    let formatted_table = "\
| **Metric** | **Value** | **Budget** | **Status** |
| --- | --- | --- | --- |
| `Frame p50` | `2.1 ms` | `8.3 ms` | **Pass** |
| `Row` | `#9999` | `10,000` | **Active** |";
    let (fmt_ref_140, _) = measure_markdown_table_layout(cx, single_line_ref, 600.0, 14.0, 1.4);
    let (fmt_heights, _) = measure_markdown_table_layout(cx, formatted_table, 600.0, 14.0, 1.4);
    assert_eq!(fmt_heights.len(), 3);
    for (row_ix, &h) in fmt_heights.iter().enumerate() {
        assert!(
            (h - fmt_ref_140[0]).abs() <= 2.0,
            "formatted metric row {row_ix} wrapped unexpectedly at 140%: \
             got {h:.1}px vs single-line {:.1}px (all rows: {fmt_heights:?})",
            fmt_ref_140[0]
        );
    }
}

#[gpui_kit::test]
fn issue_354_benchmark_10k_turn_9999_table_at_900x600_with_sidebar_open_at_140_scale(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });

    let state = benchmark_10k_state();
    assert!(
        !state.sidebar_collapsed,
        "issue #354 repro requires sidebar open at 900x600"
    );

    let captured: Arc<Mutex<Vec<AppCommand>>> = Arc::new(Mutex::new(Vec::new()));
    let cb: CommandCallback = Arc::new(move |cmd| {
        if let Ok(mut guard) = captured.lock() {
            guard.push(cmd);
        }
    });

    let mut content = None;
    let handle = cx.open_window(size(px(900.), px(600.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, cb, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view constructed");

    // Extracts `(frame_w, frame_h, header_h)` for the visible turn #9999 metrics table.
    // The table frame is a rounded-8px 1px-bordered box whose inner top strip is the
    // 1px-inset header row (`border_b_1`, `w == frame_w - 2`). Checking both `header_h`
    // and `frame_h ≈ 4 * header_h` verifies that neither the header nor any of the 3 data
    // rows wrapped onto a second line.
    let extract_table_metrics = |window: &gpui_kit::Window| -> (f32, f32, f32) {
        let scale_factor = window.scale_factor();
        let quads = window.painted_quads();
        let header_candidates: Vec<(f32, f32, f32, f32)> = quads
            .iter()
            .filter_map(|q| {
                let b = q.border_widths.bottom.0 / scale_factor;
                let t = q.border_widths.top.0 / scale_factor;
                let w = q.bounds.size.width.0 / scale_factor;
                let h = q.bounds.size.height.0 / scale_factor;
                if (b - 1.0).abs() < 0.25 && t < 0.1 && w >= 250.0 && h >= 20.0 {
                    Some((
                        q.bounds.origin.x.0 / scale_factor,
                        q.bounds.origin.y.0 / scale_factor,
                        w,
                        h,
                    ))
                } else {
                    None
                }
            })
            .collect();

        quads
            .iter()
            .filter_map(|q| {
                let r = q.corner_radii.top_left.0 / scale_factor;
                let bw = q.border_widths.top.0 / scale_factor;
                let fx = q.bounds.origin.x.0 / scale_factor;
                let fy = q.bounds.origin.y.0 / scale_factor;
                let fw = q.bounds.size.width.0 / scale_factor;
                let fh = q.bounds.size.height.0 / scale_factor;
                if (r - 8.0).abs() >= 0.5 || (bw - 1.0).abs() >= 0.25 || fw < 250.0 || fh < 80.0 {
                    return None;
                }
                let header_h = header_candidates.iter().find_map(|&(hx, hy, hw, hh)| {
                    if (hx - (fx + 1.0)).abs() <= 1.5
                        && (hy - (fy + 1.0)).abs() <= 1.5
                        && (hw - (fw - 2.0)).abs() <= 2.0
                    {
                        Some(hh)
                    } else {
                        None
                    }
                })?;
                Some((fy, fw, fh, header_h))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, fw, fh, hh)| (fw, fh, hh))
            .expect("turn #9999 metrics table frame + header row should be painted at 900x600")
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);
        window.render_frame(cx);

        // 100% scale: all 4 rows of turn #9999 metrics table have uniform single-line height.
        let (frame_w_100, frame_h_100, header_h_100) = extract_table_metrics(window);
        assert!(
            (400.0..=700.0).contains(&frame_w_100),
            "expected metrics table inside 900px window with sidebar open, got width {frame_w_100:.1}px"
        );
        let expected_h_100 = 4.0 * header_h_100 + 1.0;
        assert!(
            (frame_h_100 - expected_h_100).abs() <= 4.0,
            "turn #9999 table rows should all be single-line at 100% scale: \
             frame_h={frame_h_100:.1}px, header_h={header_h_100:.1}px (expected ~{expected_h_100:.1}px)"
        );

        // Live switch to 140% scale (exact issue #354 repro: 900x600, sidebar open, turn #9999).
        view.update(cx, |v, cx| {
            v.set_ui_font_scale(1.40, cx);
        });
        window.render_frame(cx);
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);
        window.render_frame(cx);

        assert!((view.read(cx).state().ui_font_scale - 1.40).abs() < 1e-4);
        assert!(
            (f32::from(window.rem_size()) - 19.6).abs() < 0.05,
            "expected 19.6px rem_size at 140% scale, got {:?}",
            window.rem_size()
        );

        let (_frame_w_140, frame_h_140, header_h_140) = extract_table_metrics(window);
        // Header row must scale up smoothly without wrapping to 2 lines (~73px vs ~43.5px).
        assert!(
            header_h_140 > header_h_100 && header_h_140 < header_h_100 * 1.55,
            "header row wrapped at 140% scale: header_h_100={header_h_100:.1}px, header_h_140={header_h_140:.1}px"
        );
        // Total 4-row table frame height must equal 4 uniform single-line rows (no body row wrap).
        let expected_h_140 = 4.0 * header_h_140 + 1.0;
        assert!(
            (frame_h_140 - expected_h_140).abs() <= 4.0,
            "turn #9999 metrics table body row wrapped at 140% scale (900x600 with sidebar open): \
             frame_h={frame_h_140:.1}px, header_h={header_h_140:.1}px (expected ~{expected_h_140:.1}px)"
        );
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

#[gpui_kit::test]
fn empty_state_and_quick_ask_controls_work_from_the_keyboard(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.active_tree = None;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let preset_id = view.read(cx).state().presets[1].id;
        let chip_id = ("empty-preset", preset_id.as_uuid().as_u128() as usize);
        tab_to_implicit(chip_id, window, cx);
        window.press("space", cx);
        assert_eq!(view.read(cx).state().active_preset_id, Some(preset_id));

        tab_to_implicit("empty-card-import", window, cx);
        window.press("enter", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Data);

        view.update(cx, |v, cx| v.open_quick_ask(window, cx));
        tab_to_implicit("quick-ask-model-chip", window, cx);
        window.press("enter", cx);
        assert!(view.read(cx).state().quick_ask.model_picker_open);
        let options = view.read(cx).state().quick_ask_model_options();
        let current = view.read(cx).state().quick_ask.model_id.clone();
        let other = options
            .iter()
            .position(|option| option.model_id != current)
            .expect("another model is listed");
        tab_to_implicit(
            gpui_kit::SharedString::from(format!("quick-ask-model-option-{other}")),
            window,
            cx,
        );
        window.press("enter", cx);
        let quick_ask = &view.read(cx).state().quick_ask;
        assert!(!quick_ask.model_picker_open);
        assert_eq!(quick_ask.model_id, options[other].model_id);
    })
    .unwrap();
}

#[gpui_kit::test]
fn chat_and_settings_choices_work_from_the_keyboard(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    // Tall enough to show the whole Inspector.
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(1440.), px(1800.)));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        tab_to_implicit("composer-att-0", window, cx);
        window.press("enter", cx);
        assert!(view.read(cx).state().preview_attachment_id.is_some());

        let editor_open = view.read(cx).state().inspector_system_prompt_open;
        tab_to_implicit("inspector-system-prompt-toggle", window, cx);
        window.press("enter", cx);
        assert_ne!(
            view.read(cx).state().inspector_system_prompt_open,
            editor_open
        );

        tab_to_implicit(("branch-map-node", 0usize), window, cx);
        window.press("enter", cx);
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|command| matches!(command, AppCommand::SelectBranchNode { .. }))
        );

        view.update(cx, |v, cx| {
            v.state_mut().settings_tab = SettingsTab::General;
            v.set_mode(AppMode::Settings, window, cx);
        });
        tab_to_implicit("send-mode-mod-enter", window, cx);
        window.press("space", cx);
        assert_eq!(
            view.read(cx).state().send_mode,
            shale_core::SendMode::ModEnterSends
        );
        tab_to_implicit("font-size-16", window, cx);
        window.press("enter", cx);
        assert_eq!(view.read(cx).state().ui_font_size_px(), 16.0);

        view.update(cx, |v, cx| {
            v.state_mut().settings_tab = SettingsTab::Appearance;
            cx.notify();
        });
        tab_to_implicit("theme-tile-light", window, cx);
        window.press("enter", cx);
        assert_eq!(view.read(cx).state().active_theme_name, "Shale Light");
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_358_all_builtin_themes_satisfy_wcag_aa_contrast_on_composited_surfaces(
    cx: &mut TestAppContext,
) {
    const WCAG_AA: f64 = 4.5;
    const WCAG_AAA: f64 = 7.0;

    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let themes = shale_ui::builtin_all_themes();
        assert_eq!(themes.len(), 8, "expected all 8 built-in themes");

        for theme_tokens in themes {
            let theme_name = theme_tokens.name.clone();
            let is_high_contrast = shale_ui::is_high_contrast_theme_name(&theme_name);

            view.update(cx, |v, cx| {
                v.apply_named_theme(theme_tokens.clone(), cx);
            });
            window.render_frame(cx);

            let t = cx.theme();
            let p = shale_ui::ShalePalette::from_app(cx);
            let surfaces = [
                ("background", p.background),
                ("surface/sidebar", p.surface),
                ("elevated", p.elevated),
                ("sidebar_hover", p.sidebar_hover),
                ("popover", p.popover),
                ("muted/code_bg", p.muted),
            ];

            // 1. Primary, muted, tertiary, accent, and semantic status text on every UI surface.
            let palette_foregrounds = [
                ("foreground", p.foreground),
                ("muted_foreground", p.muted_foreground),
                ("tertiary", p.tertiary),
                ("primary", p.primary),
                ("success", p.success),
                ("warning", p.warning),
                ("danger", p.danger),
                ("info", p.info),
            ];
            for (fg_name, fg) in palette_foregrounds {
                for (surf_name, surf) in surfaces {
                    let ratio = shale_ui::hsla_contrast_ratio_over(fg, surf);
                    assert!(
                        ratio >= WCAG_AA,
                        "{theme_name}: {fg_name} ({}) on {surf_name} ({}) contrast {ratio:.2}:1 < {WCAG_AA:.1}:1",
                        shale_ui::hsla_to_core_rgba(fg),
                        shale_ui::hsla_to_core_rgba(surf),
                    );
                }
            }

            // 2. JSON / inline syntax palette colors on code/card surfaces.
            let code_surfaces = [
                ("background", p.background),
                ("surface", p.surface),
                ("muted/code_bg", p.muted),
                ("elevated", p.elevated),
            ];
            let palette_syntax = [
                ("syntax_key", p.syntax_key),
                ("syntax_string", p.syntax_string),
                ("syntax_number", p.syntax_number),
                ("syntax_punct", p.syntax_punct),
            ];
            for (tok_name, fg) in palette_syntax {
                for (surf_name, surf) in code_surfaces {
                    let ratio = shale_ui::hsla_contrast_ratio_over(fg, surf);
                    assert!(
                        ratio >= WCAG_AA,
                        "{theme_name}: {tok_name} ({}) on {surf_name} ({}) contrast {ratio:.2}:1 < {WCAG_AA:.1}:1",
                        shale_ui::hsla_to_core_rgba(fg),
                        shale_ui::hsla_to_core_rgba(surf),
                    );
                }
            }

            // 3. HighlightTheme syntax tokens (comments, keywords, strings, etc.) on editor & code block surfaces.
            let hl = &t.highlight_theme.style;
            let editor_bg = hl.editor_background.unwrap_or(p.surface);
            let highlight_surfaces = [
                ("editor.background", editor_bg),
                ("surface", p.surface),
                ("muted/code_bg", p.muted),
                ("background", p.background),
                ("elevated", p.elevated),
            ];
            for token_name in [
                "comment",
                "comment.doc",
                "keyword",
                "string",
                "function",
                "type",
                "number",
                "operator",
                "constant",
                "variable",
                "punctuation",
            ] {
                let fg = hl
                    .syntax
                    .style(token_name)
                    .and_then(|s| s.color)
                    .unwrap_or_else(|| {
                        panic!("{theme_name}: missing highlight syntax color for `{token_name}`")
                    });
                for (surf_name, surf) in highlight_surfaces {
                    let ratio = shale_ui::hsla_contrast_ratio_over(fg, surf);
                    assert!(
                        ratio >= WCAG_AA,
                        "{theme_name}: highlight `{token_name}` ({}) on {surf_name} ({}) contrast {ratio:.2}:1 < {WCAG_AA:.1}:1",
                        shale_ui::hsla_to_core_rgba(fg),
                        shale_ui::hsla_to_core_rgba(surf),
                    );
                }
            }

            // 4. Diff text on its translucent tint, composited over the surface the view paints
            // behind it: the artifact pane uses `surface`, Arena columns use `background`.
            for (base_name, base) in [
                ("artifact/surface", p.surface),
                ("arena/background", p.background),
            ] {
                for (row_name, row) in [
                    ("added", p.diff_row_colors(p.success, base)),
                    ("removed", p.diff_row_colors(p.danger, base)),
                    ("active hunk", p.active_hunk_colors(base)),
                ] {
                    assert!(row.tint.a < 1.0, "{theme_name}: {row_name} tint is opaque");
                    let painted = base.blend(row.tint);
                    for (text_name, text) in [
                        ("accent text", row.accent_text),
                        ("line number", row.muted_text),
                        ("content", p.foreground),
                    ] {
                        let ratio = shale_ui::hsla_contrast_ratio_over(text, painted);
                        assert!(
                            ratio >= WCAG_AA,
                            "{theme_name}: {row_name} {text_name} ({}) on {base_name} tint ({}) contrast {ratio:.2}:1 < {WCAG_AA:.1}:1",
                            shale_ui::hsla_to_core_rgba(text),
                            shale_ui::hsla_to_core_rgba(painted),
                        );
                    }
                }
            }

            // 5. Find-in-chat text on the inactive match highlight, over an assistant message,
            // a user message and a code block, and warning text on its own tints.
            for (surf_name, base) in [
                ("background", p.background),
                ("surface", p.surface),
                ("popover", p.popover),
                ("muted/code_bg", p.muted),
            ] {
                let mut pairs = vec![("find match", p.foreground, p.find_match_tint())];
                for opacity in [0.10, 0.12, 0.14] {
                    pairs.push(("warning badge", p.warning_on_tint, p.warning_tint(opacity)));
                    for (name, text, color) in [
                        ("primary badge", p.primary_on_tint, p.primary),
                        ("success badge", p.success_on_tint, p.success),
                        ("danger badge", p.danger_on_tint, p.danger),
                        // Badge of a local provider.
                        ("neutral badge", p.muted_foreground, p.tertiary),
                        // Location in a citation pill, size of a previewed attachment.
                        ("text beside a badge", p.muted_foreground, p.primary),
                    ] {
                        if name == "neutral badge" && opacity > 0.12 {
                            continue;
                        }
                        pairs.push((name, text, color.opacity(opacity)));
                    }
                    // Secondary line of the command palette's "no match" notice.
                    pairs.push(("warning notice", p.muted_foreground, p.warning_tint(opacity)));
                }
                for (pair_name, text, tint) in pairs {
                    let painted = base.blend(tint);
                    let ratio = shale_ui::hsla_contrast_ratio_over(text, painted);
                    assert!(
                        ratio >= WCAG_AA,
                        "{theme_name}: {pair_name} text ({}) on {surf_name} tint ({}) contrast {ratio:.2}:1 < {WCAG_AA:.1}:1",
                        shale_ui::hsla_to_core_rgba(text),
                        shale_ui::hsla_to_core_rgba(painted),
                    );
                }
            }

            // 5b. Text on tints that the stored colors do not cover: badges on `elevated` and the
            // provider letter beside a message.
            let mut one_off_pairs = vec![
                ("artifact badge", p.primary, 0.16, p.elevated),
                ("slash command chip", p.primary, 0.12, p.elevated),
            ];
            for kind in [
                ProviderKind::OpenAi,
                ProviderKind::Anthropic,
                ProviderKind::Google,
                ProviderKind::OpenRouter,
                ProviderKind::Ollama,
                ProviderKind::LmStudio,
                ProviderKind::OpenAiCompatible,
            ] {
                let dot = shale_ui::provider_dot_color(kind, p.is_dark);
                one_off_pairs.push(("provider letter", dot, 0.18, p.background));
            }
            for (pair_name, color, opacity, base) in one_off_pairs {
                let text = p.text_on_tint(color, opacity, base);
                let ratio =
                    shale_ui::hsla_contrast_ratio_over(text, base.blend(color.opacity(opacity)));
                assert!(
                    ratio >= WCAG_AA,
                    "{theme_name}: {pair_name} contrast {ratio:.2}:1 < {WCAG_AA:.1}:1"
                );
            }

            // 6. Primary fill and semantic tag foregrounds on their filled backgrounds. Filled
            // danger buttons read the separate `button_danger*` tokens, which are not covered here.
            for (pair_name, fg, bg) in [
                ("primary_foreground/primary", t.primary_foreground, t.primary),
                ("success_foreground/success", t.success_foreground, t.success),
                ("warning_foreground/warning", t.warning_foreground, t.warning),
                ("danger_foreground/danger", t.danger_foreground, t.danger),
                ("info_foreground/info", t.info_foreground, t.info),
            ] {
                let ratio = shale_ui::hsla_contrast_ratio_over(fg, bg);
                assert!(
                    ratio >= WCAG_AA,
                    "{theme_name}: {pair_name} ({} on {}) contrast {ratio:.2}:1 < {WCAG_AA:.1}:1",
                    shale_ui::hsla_to_core_rgba(fg),
                    shale_ui::hsla_to_core_rgba(bg),
                );
            }

            // 7. High-contrast themes preserve WCAG AAA primary text & border contrast.
            if is_high_contrast {
                for (surf_name, surf) in surfaces {
                    let ratio = shale_ui::hsla_contrast_ratio_over(p.foreground, surf);
                    assert!(
                        ratio >= WCAG_AAA,
                        "{theme_name}: high-contrast foreground on {surf_name} contrast {ratio:.2}:1 < {WCAG_AAA:.1}:1"
                    );
                }
                let border_ratio = shale_ui::hsla_contrast_ratio_over(p.border, p.background);
                assert!(
                    border_ratio >= WCAG_AA,
                    "{theme_name}: high-contrast border on background contrast {border_ratio:.2}:1 < {WCAG_AA:.1}:1"
                );
                for (surf_name, surf) in surfaces {
                    let ratio = shale_ui::hsla_contrast_ratio_over(p.input_border, surf);
                    assert!(
                        ratio >= WCAG_AA,
                        "{theme_name}: text field border on {surf_name} contrast {ratio:.2}:1 < {WCAG_AA:.1}:1"
                    );
                }
                // gpui-kit fills a selected outline button with 70% of the `input` color.
                let selected_fill = t.input.mix_oklab(t.transparent, 0.7);
                for (surf_name, surf) in surfaces {
                    let ratio = shale_ui::hsla_contrast_ratio_over(
                        t.button_foreground,
                        surf.blend(selected_fill),
                    );
                    assert!(
                        ratio >= WCAG_AA,
                        "{theme_name}: selected button on {surf_name} contrast {ratio:.2}:1 < {WCAG_AA:.1}:1"
                    );
                }
                let primary_fg_ratio =
                    shale_ui::hsla_contrast_ratio_over(p.primary_foreground, p.primary);
                assert!(
                    primary_fg_ratio >= WCAG_AAA,
                    "{theme_name}: high-contrast primary_foreground on primary contrast {primary_fg_ratio:.2}:1 < {WCAG_AAA:.1}:1"
                );
            }
        }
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
            7,
            "expected all 7 Settings -> General switches to be observed"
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
            (
                "general-restore-last-chat",
                "Reopen last chat at launch",
                view.read(cx).state().restore_last_conversation,
            ),
            (
                "general-system-notifications",
                "System notifications",
                view.read(cx).state().system_notifications,
            ),
            (
                "general-check-updates-on-startup",
                "Check for updates on startup",
                view.read(cx).state().check_updates_on_startup,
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

        // Scroll to the Updates card and verify keyboard toggling of the startup update switch.
        window.scroll(
            "settings-content-pane",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-5000.))),
            cx,
        );
        window.render_frame(cx);
        let initial_check_updates = view.read(cx).state().check_updates_on_startup;
        window.click("general-check-updates-on-startup", cx);
        assert_eq!(
            view.read(cx).state().check_updates_on_startup,
            !initial_check_updates
        );
        assert_eq!(
            window
                .find_by_label("Check for updates on startup")
                .checked(),
            Some(!initial_check_updates)
        );
        window.press("space", cx);
        assert_eq!(
            view.read(cx).state().check_updates_on_startup,
            initial_check_updates
        );
        assert_eq!(
            window
                .find_by_label("Check for updates on startup")
                .checked(),
            Some(initial_check_updates)
        );

        // 2. Audit switches on every Settings tab so no unlabeled switch slips through. The match
        // is exhaustive, so a new tab must state how many switches it is expected to show.
        for &tab in SettingsTab::ALL {
            let min_switches = match tab {
                SettingsTab::General => 4,
                SettingsTab::Appearance => 3,
                SettingsTab::Data => 2,
                SettingsTab::Mcp | SettingsTab::UsageCost => 1,
                SettingsTab::Providers
                | SettingsTab::Presets
                | SettingsTab::Prompts
                | SettingsTab::Keybindings => 0,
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

fn imported_theme_549() -> shale_core::ShaleThemeTokens {
    let mut theme = shale_core::ShaleThemeTokens::shale_dark();
    theme.name = "My Imported Theme".into();
    theme.background = shale_core::RgbaColor::rgb(0x2E, 0x34, 0x40);
    theme
}

fn themes_event_549() -> CoreEvent {
    CoreEvent::ThemesImported {
        themes: vec![
            shale_core::ShaleThemeTokens::gruvbox_dark(),
            imported_theme_549(),
        ],
    }
}

fn preferences_event_549(theme_name: &str, is_dark: bool) -> CoreEvent {
    CoreEvent::PreferencesLoaded {
        preferences: shale_core::AppPreferences {
            active_theme_name: theme_name.into(),
            is_dark,
            ..Default::default()
        },
    }
}

#[gpui_kit::test]
fn issue_549_imported_theme_is_restored_in_either_event_order(cx: &mut TestAppContext) {
    let imported_bg = shale_ui::theme::core_rgba_to_hsla(imported_theme_549().background);
    let preferences = || preferences_event_549("My Imported Theme", true);
    for events in [
        [preferences(), themes_event_549()],
        [themes_event_549(), preferences()],
    ] {
        let (handle, view, _) = mount_window(cx, shale_ui::ShaleUiState::default());
        cx.update_window(handle.into(), |_, window, cx| {
            assert_ne!(cx.theme().background, imported_bg);
            for event in events {
                view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
            }
            assert_eq!(cx.theme().background, imported_bg);
            assert_eq!(
                view.read(cx).state().effective_theme().name,
                "My Imported Theme"
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn issue_549_unavailable_theme_falls_back_to_matching_builtin(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, shale_ui::ShaleUiState::default());
    cx.update_window(handle.into(), |_, window, cx| {
        let event = preferences_event_549("Gone Theme", false);
        view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
        assert!(!cx.theme().is_dark());
        let state = view.read(cx).state();
        assert_eq!(state.effective_theme().name, "Shale Light");
        // The saved choice is kept, so it returns once the theme is readable again.
        assert_eq!(state.active_theme_name, "Gone Theme");
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_549_new_window_inherits_the_global_theme(cx: &mut TestAppContext) {
    let (first, view, _) = mount_window(cx, shale_ui::ShaleUiState::default());
    cx.update_window(first.into(), |_, window, cx| {
        let event = preferences_event_549("Shale Light", false);
        view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
        assert!(!cx.theme().is_dark());
    })
    .unwrap();

    let mut secondary_state = shale_ui::ShaleUiState::default();
    secondary_state.multi_window_scoped = true;
    secondary_state.inherit_global_theme = true;
    let (second, second_view, _) = mount_window(cx, secondary_state);
    cx.update_window(second.into(), |_, window, cx| {
        assert!(
            !cx.theme().is_dark(),
            "opening a window must not restyle the app"
        );

        // Preferences naming a theme this window has not received yet must not reset it either.
        let event = preferences_event_549("My Imported Theme", true);
        second_view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
        assert!(!cx.theme().is_dark());

        second_view.update(cx, |v, cx| {
            v.apply_core_event(themes_event_549(), window, cx);
        });
        assert_eq!(
            cx.theme().background,
            shale_ui::theme::core_rgba_to_hsla(imported_theme_549().background)
        );
    })
    .unwrap();
}

#[test]
fn issue_549_core_and_ui_agree_on_builtin_theme_names() {
    for theme in shale_ui::theme::builtin_all_themes() {
        assert!(
            shale_core::is_builtin_theme_name(&theme.name),
            "{}",
            theme.name
        );
    }
    assert!(!shale_core::is_builtin_theme_name("My Imported Theme"));
}

#[gpui_kit::test]
fn issue_686_pasted_theme_is_parsed_in_the_background_and_applied_readable(
    cx: &mut TestAppContext,
) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Appearance", cx);
        let input = view.read(cx).zed_theme_input().clone();
        input.update(cx, |state, cx| {
            state.set_value(
                r##"{"name": "x", "themes": [{"name": "Pale", "style": {
                    "background": "#fafafa", "text.accent": "#fabd2f", "text.muted": "#00000030"
                }}]}"##,
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let before = view.read(cx).state().active_theme_name.clone();
        window.click("apply-zed-theme-btn", cx);
        // Nothing was parsed inside the click handler.
        assert_eq!(view.read(cx).state().active_theme_name, before);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let state = view.read(cx).state();
        assert_eq!(state.active_theme_name, "Pale");
        assert!(!state.is_dark);
        assert!(state.custom_themes.iter().any(|theme| theme.name == "Pale"));
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|command| matches!(command, AppCommand::ImportZedTheme { .. }))
        );

        let p = shale_ui::ShalePalette::from_app(cx);
        for (name, color) in [
            ("foreground", p.foreground),
            ("muted_foreground", p.muted_foreground),
            ("tertiary", p.tertiary),
            ("primary", p.primary),
            ("info", p.info),
            ("syntax_punct", p.syntax_punct),
        ] {
            for surface in [
                p.background,
                p.surface,
                p.elevated,
                p.muted,
                p.sidebar_hover,
            ] {
                let ratio = shale_ui::hsla_contrast_ratio_over(color, surface);
                assert!(ratio >= 4.5, "{name} is {ratio:.2}:1");
            }
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_686_theme_sharing_shale_dark_surfaces_checks_its_own_raised_surface(
    cx: &mut TestAppContext,
) {
    let mut theme = shale_core::ShaleThemeTokens::shale_dark();
    theme.name = "Shale Dark lookalike".into();
    theme.elevated_surface = shale_core::RgbaColor::rgb(0x40, 0x42, 0x4a);
    cx.update(|cx| {
        gpui_kit::init(cx);
        shale_ui::apply_shale_theme(&theme, cx);
        let p = shale_ui::ShalePalette::from_app(cx);
        for surface in [
            p.background,
            p.surface,
            p.elevated,
            p.popover,
            p.sidebar_hover,
        ] {
            let ratio = shale_ui::hsla_contrast_ratio_over(p.tertiary, surface);
            assert!(ratio >= 4.5, "tertiary is {ratio:.2}:1");
        }
    });
}

fn live_region_node_json(
    id: &str,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) -> String {
    window.render_frame(cx);
    let tree = window.debug_a11y_tree_json().expect("accessibility tree");
    let marker = format!(r#""element_id": "Name(\"{id}\")""#);
    assert_eq!(tree.matches(&marker).count(), 1, "one node for {id}");
    let node = tree.split(&marker).nth(1).expect("region node").to_owned();
    let node = node.split("\"accesskit_id\"").next().unwrap().to_owned();
    assert!(node.contains(r#""role": "Status""#), "{node}");
    node
}

#[gpui_kit::test]
fn issue_987_arena_blind_mode_toggle_and_reveal_announce_to_live_region(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    let (handle, view, _commands) = mount_window(cx, state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Toggle blind mode ON.
        window.click("arena-blind-toggle", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Blind mode on"),
            "expected polite blind mode on announcement, got {polite}"
        );
        assert_eq!(
            view.read(cx).state().assertive_announcements.region_text(),
            ""
        );

        // 2. Start a blind session and reveal via toolbar Reveal button.
        let make_session = |prompt: &str, err_first: bool| {
            let mut c0 =
                ArenaColumn::new(ProviderKind::Anthropic, "claude-a", ModelParams::default());
            if err_first {
                c0.status = MessageStatus::Error("HTTP 500".into());
            } else {
                c0.content = "First answer".into();
                c0.status = MessageStatus::Complete;
            }
            let mut c1 = ArenaColumn::new(ProviderKind::OpenAi, "gpt-b", ModelParams::default());
            c1.content = "Second answer".into();
            c1.status = MessageStatus::Complete;
            ArenaSession::new(prompt, vec![c0, c1]).unwrap()
        };

        let s1 = make_session("Blind reveal toolbar", false);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(s1),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.click("arena-blind-reveal", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Model identities revealed"),
            "expected toolbar reveal announcement, got {polite}"
        );
        let reveal1 = view
            .read(cx)
            .state()
            .polite_announcements
            .region_text()
            .to_owned();

        // 3. Start a blind session with an errored column and reveal via inline error button.
        let s2 = make_session("Blind reveal error card", true);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(s2),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.click("arena-col-reveal-0", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Model identities revealed"),
            "expected column error reveal announcement, got {polite}"
        );
        let reveal2 = view
            .read(cx)
            .state()
            .polite_announcements
            .region_text()
            .to_owned();
        assert_ne!(
            reveal1, reveal2,
            "repeated reveal must update region text so screen readers speak it again"
        );

        // 4. Start a blind session and pick a winner while blind -> announces reveal.
        let s3 = make_session("Blind reveal vote", false);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(s3),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.click("arena-pick-winner-0", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Model identities revealed"),
            "expected blind vote reveal announcement, got {polite}"
        );
        let reveal3 = view
            .read(cx)
            .state()
            .polite_announcements
            .region_text()
            .to_owned();
        assert_ne!(
            reveal2, reveal3,
            "blind vote reveal must update region text"
        );

        // 5. Toggle blind mode OFF.
        window.click("arena-blind-toggle", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Blind mode off"),
            "expected polite blind mode off announcement, got {polite}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_987_sidebar_bulk_selection_archive_and_tags_announce_to_live_region(
    cx: &mut TestAppContext,
) {
    use gpui_kit::InputEvent as _;

    let now = chrono::Utc::now();
    let make_conv = |title: &str| shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: title.into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: now,
        updated_at: now,
        message_count: 1,
        preview: None,
    };
    let mut state = demo_showcase_state();
    state.conversations = vec![make_conv("Alpha"), make_conv("Beta"), make_conv("Gamma")];
    let (handle, view, _commands) = mount_window(cx, state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let click_with_mods = |id: &'static str,
                               modifiers: gpui_kit::Modifiers,
                               window: &mut gpui_kit::Window,
                               cx: &mut gpui_kit::App| {
            let pos = window.find(id).bounds().center();
            window.dispatch_event(
                gpui_kit::MouseDownEvent {
                    button: gpui_kit::MouseButton::Left,
                    position: pos,
                    modifiers,
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                gpui_kit::MouseUpEvent {
                    button: gpui_kit::MouseButton::Left,
                    position: pos,
                    modifiers,
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
        };
        let cmd_mod = gpui_kit::Modifiers {
            platform: true,
            ..Default::default()
        };
        let shift_mod = gpui_kit::Modifiers {
            shift: true,
            ..Default::default()
        };

        // 1. Cmd/Ctrl-click selects 1 chat; Shift-click selects range of 3 chats.
        click_with_mods("sidebar-thread-0", cmd_mod, window, cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("1 chat selected"),
            "expected 1 chat selected announcement, got {polite}"
        );

        click_with_mods("sidebar-thread-2", shift_mod, window, cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("3 chats selected"),
            "expected 3 chats selected announcement, got {polite}"
        );

        // 2. Clear selection button announces cleared.
        window.click("sidebar-bulk-clear", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Selection cleared"),
            "expected Selection cleared announcement, got {polite}"
        );

        // 3. Select one, click Select All, then clear via Escape.
        click_with_mods("sidebar-thread-0", cmd_mod, window, cx);
        window.render_frame(cx);
        window.click("sidebar-bulk-select-all", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("3 chats selected"),
            "expected select all announcement, got {polite}"
        );

        view.read(cx).focus_handle(cx).focus(window, cx);
        window.press("escape", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Selection cleared"),
            "expected Escape selection cleared announcement, got {polite}"
        );

        // 4. Bulk archive 2 chats announces archive count without redundant selection-cleared text.
        click_with_mods("sidebar-thread-0", cmd_mod, window, cx);
        window.render_frame(cx);
        click_with_mods("sidebar-thread-1", cmd_mod, window, cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(polite.contains("2 chats selected"), "{polite}");

        window.click("sidebar-bulk-archive", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Archived 2 chats"),
            "expected bulk archive announcement, got {polite}"
        );
        assert!(
            !polite.contains("Selection cleared"),
            "bulk archive must not append redundant Selection cleared: {polite}"
        );

        // 5. Add and remove a tag on the remaining active chat, then archive it individually.
        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-add-tag", cx);
        let tag_input = view.read(cx).tag_input().clone();
        tag_input.update(cx, |s, cx| s.set_value("urgent", window, cx));
        window.render_frame(cx);
        window.click("sidebar-tag-confirm", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Added tag urgent"),
            "expected tag added announcement, got {polite}"
        );

        window.click("thread-action-rm-tag-0", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Removed tag urgent"),
            "expected tag removed announcement, got {polite}"
        );

        window.click("thread-action-archive", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Archived 1 chat"),
            "expected single archive announcement, got {polite}"
        );

        // 6. All chats are now archived; toggle archived visibility and unarchive the first row.
        window.click("sidebar-toggle-archived", cx);
        window.render_frame(cx);
        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-archive", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Unarchived 1 chat"),
            "expected single unarchive announcement, got {polite}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_987_inspector_tabs_and_request_snapshot_outcomes_announce_to_live_region(
    cx: &mut TestAppContext,
) {
    let conv = Conversation::new("Inspector a11y");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let m1 = Message::assistant(
        conv_id,
        None,
        ProviderKind::OpenAi,
        "gpt-5.4",
        "First reply",
        MessageStatus::Complete,
    );
    let m1_id = m1.id;
    let m2 = Message::assistant(
        conv_id,
        Some(m1_id),
        ProviderKind::OpenAi,
        "gpt-5.4",
        "Second reply",
        MessageStatus::Complete,
    );
    let m2_id = m2.id;
    let _ = tree.insert_message(m1);
    let _ = tree.insert_message(m2);

    let mut state = demo_showcase_state();
    state.active_tree = Some(tree);
    state.inspector_collapsed = false;
    state.inspected_message_id = Some(m1_id);
    let (handle, view, _commands) = mount_window(cx, state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Clicking Message tab announces tab switch.
        window.click("inspector-tab-message", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Inspector: Message"),
            "expected Inspector: Message announcement, got {polite}"
        );

        // 2. Clicking Request tab announces tab switch + loading start.
        window.click("inspector-tab-request", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Inspector: Request"),
            "expected Inspector: Request announcement, got {polite}"
        );
        assert!(
            polite.contains("Loading request snapshot…"),
            "expected loading announcement, got {polite}"
        );

        // 3. Delivering matching snapshot announces loaded outcome.
        let win_id = view.read(cx).state().window_id;
        let seq_m1 = view.read(cx).state().inspected_request_seq;
        let snapshot = shale_core::MessageRequestSnapshot {
            provider: ProviderKind::OpenAi,
            model: "gpt-5.4".into(),
            params: ModelParams::default(),
            system_prompt: None,
            native_web_search: false,
            supports_vision: true,
            image_output: None,
            discovered_max_output_tokens: None,
            num_ctx: None,
            tools_rejected: false,
            captured_at: chrono::Utc::now(),
            rounds: Vec::new(),
            omitted_rounds: 0,
            truncated: false,
        };
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::MessageRequestLoaded {
                    window_id: win_id,
                    request_seq: seq_m1,
                    conversation_id: conv_id,
                    message_id: m1_id,
                    snapshot: Some(Box::new(snapshot)),
                },
                window,
                cx,
            );
        });
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Request snapshot loaded"),
            "expected snapshot loaded announcement, got {polite}"
        );

        // 4. Following latest (m2) and resolving with None announces unavailable outcome.
        window.click("inspector-request-follow-latest-btn", cx);
        window.render_frame(cx);
        let seq_m2 = view.read(cx).state().inspected_request_seq;
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::MessageRequestLoaded {
                    window_id: win_id,
                    request_seq: seq_m2,
                    conversation_id: conv_id,
                    message_id: m2_id,
                    snapshot: None,
                },
                window,
                cx,
            );
        });
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("No request snapshot recorded"),
            "expected snapshot unavailable announcement, got {polite}"
        );

        // 5. Keyboard ArrowRight wraps from Request tab to Overview tab and announces it.
        tab_to("inspector-tab-request", window, cx);
        window.press("right", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Inspector: Overview"),
            "expected keyboard tab switch announcement, got {polite}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_987_keybinding_recorder_and_conflicts_announce_polite_and_assertive(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Keybindings;
    let (handle, view, _commands) = mount_window(cx, state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Global recorder arm & button cancel emit polite announcements.
        window.click("global-hotkey-record-btn", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Recording global shortcut"),
            "expected global recorder start announcement, got {polite}"
        );

        window.click("global-hotkey-record-btn", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Shortcut recording canceled"),
            "expected global recorder toggle cancel announcement, got {polite}"
        );

        // 2. Global recorder arm & Escape cancel.
        window.click("global-hotkey-record-btn", cx);
        window.render_frame(cx);
        window.press("escape", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Shortcut recording canceled"),
            "expected Escape cancel announcement, got {polite}"
        );

        // 3. Global shortcut conflict banner emits an ASSERTIVE announcement.
        window.click("global-hotkey-record-btn", cx);
        window.render_frame(cx);
        window.press(&mod_shortcut("k"), cx);
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert!(window.try_find("global-hotkey-conflict-banner").is_some());
        assert!(
            assertive.contains("Global shortcut conflict") && assertive.contains("Command Palette"),
            "expected assertive global conflict announcement, got {assertive}"
        );

        // 4. Valid global shortcut save emits a polite announcement.
        window.click("global-hotkey-record-btn", cx);
        window.render_frame(cx);
        window.press("alt-shift-q", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Global shortcut saved:"),
            "expected global shortcut saved announcement, got {polite}"
        );

        // 5. OS-level hotkey error event emits an ASSERTIVE announcement.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::GlobalHotkeyStatusUpdated {
                    status: shale_core::GlobalHotkeyStatus {
                        state: shale_core::GlobalHotkeyState::Error,
                        backend: "X11".into(),
                        shortcut: "Alt+Shift+Q".into(),
                        portal_trigger_description: None,
                        diagnostic: Some("Hotkey already registered by OS".into()),
                        fallback_instructions: None,
                    },
                },
                window,
                cx,
            );
        });
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert!(
            assertive.contains("Global shortcut conflict")
                && assertive.contains("Hotkey already registered by OS"),
            "expected assertive OS conflict announcement, got {assertive}"
        );

        // 6. In-app recorder arm & Escape cancel emit polite announcements.
        scroll_settings_until_visible(window, "keybinding-record-shale::ToggleSidebar", cx);
        window.click("keybinding-record-shale::ToggleSidebar", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Recording shortcut for Toggle sidebar"),
            "expected in-app recorder start announcement, got {polite}"
        );

        window.press("escape", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Shortcut recording canceled"),
            "expected in-app Escape cancel announcement, got {polite}"
        );

        // 7. In-app shortcut conflict banner emits an ASSERTIVE announcement.
        scroll_settings_until_visible(window, "keybinding-record-shale::ToggleSidebar", cx);
        window.click("keybinding-record-shale::ToggleSidebar", cx);
        window.render_frame(cx);
        window.press(&mod_shortcut("k"), cx);
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert!(window.try_find("in-app-hotkey-conflict-banner").is_some());
        assert!(
            assertive.contains("In-app shortcut conflict") && assertive.contains("Command Palette"),
            "expected assertive in-app conflict announcement, got {assertive}"
        );

        // 8. Valid in-app shortcut save & reset emit polite announcements.
        let new_sidebar = if cfg!(target_os = "macos") {
            "cmd-alt-b"
        } else {
            "ctrl-alt-b"
        };
        scroll_settings_until_visible(window, "keybinding-record-shale::ToggleSidebar", cx);
        window.click("keybinding-record-shale::ToggleSidebar", cx);
        window.render_frame(cx);
        window.press(new_sidebar, cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Saved shortcut for Toggle sidebar:"),
            "expected in-app save announcement, got {polite}"
        );

        scroll_settings_until_visible(window, "keybinding-reset-shale::ToggleSidebar", cx);
        window.click("keybinding-reset-shale::ToggleSidebar", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Reset shortcut for Toggle sidebar"),
            "expected in-app reset announcement, got {polite}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_987_keybinding_conflict_announces_on_all_settings_entry_paths(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Chat;
    state.settings_tab = SettingsTab::General;
    // Conflicts with New Window across all platforms so saved_shortcut_problem() is Some.
    state.global_quick_ask_shortcut = "CmdOrCtrl+Shift+N".into();
    let (handle, view, _commands) = mount_window(cx, state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().assertive_announcements.region_text(),
            "",
            "no conflict announcement while still in Chat mode"
        );

        // 1. Entry via Command Palette from Chat mode announces assertively once.
        view.update(cx, |v, cx| v.open_command_palette(window, cx));
        let input = view.read(cx).palette_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("Settings: Keyboard shortcuts", window, cx)
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Settings: Keyboard shortcuts")
        );
        window.click("palette-row-0", cx);
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Keybindings);
        assert!(window.try_find("global-hotkey-conflict-banner").is_some());
        assert!(
            assertive.contains("Global shortcut conflict") && assertive.contains("New Window"),
            "expected Command Palette entry to announce conflict, got {assertive}"
        );
        let after_palette = view
            .read(cx)
            .state()
            .assertive_announcements
            .region_text()
            .to_owned();
        window.render_frame(cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().assertive_announcements.region_text(),
            after_palette,
            "subsequent frames must not re-announce"
        );

        // Command Palette from another Settings tab (General -> Keybindings) also announces once.
        window.click("settings-nav-General", cx);
        window.render_frame(cx);
        view.update(cx, |v, cx| v.open_command_palette(window, cx));
        let input = view.read(cx).palette_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("Settings: Keyboard shortcuts", window, cx)
        });
        window.render_frame(cx);
        window.click("palette-row-0", cx);
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert!(
            assertive.contains("Global shortcut conflict") && assertive.contains("New Window"),
            "expected Command Palette tab switch inside Settings to announce conflict, got {assertive}"
        );
        let after_palette_in_settings = view
            .read(cx)
            .state()
            .assertive_announcements
            .region_text()
            .to_owned();
        assert_ne!(after_palette_in_settings, after_palette);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().assertive_announcements.region_text(),
            after_palette_in_settings,
            "subsequent frames after Command Palette tab switch must not re-announce"
        );

        // Trigger a transient validation conflict, then leave Settings mode: transient conflict clears.
        window.click("global-hotkey-record-btn", cx);
        window.render_frame(cx);
        window.press(&mod_shortcut("k"), cx);
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert!(assertive.contains("Command Palette"), "{assertive}");
        assert!(view.read(cx).state().global_shortcut_conflict.is_some());

        view.update(cx, |v, cx| v.set_mode(AppMode::Chat, window, cx));
        window.render_frame(cx);
        assert!(
            view.read(cx).state().global_shortcut_conflict.is_none(),
            "leaving Settings mode must clear transient global_shortcut_conflict"
        );

        // 2. Re-opening Settings when settings_tab is already Keybindings announces once.
        view.update(cx, |v, cx| v.set_mode(AppMode::Settings, window, cx));
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert!(window.try_find("global-hotkey-conflict-banner").is_some());
        assert!(
            assertive.contains("Global shortcut conflict") && assertive.contains("New Window"),
            "expected re-opening Settings on Keybindings to announce saved problem, got {assertive}"
        );
        let after_reopen = view
            .read(cx)
            .state()
            .assertive_announcements
            .region_text()
            .to_owned();
        // Calling set_mode(Settings) again while already in Settings does not re-announce.
        view.update(cx, |v, cx| v.set_mode(AppMode::Settings, window, cx));
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().assertive_announcements.region_text(),
            after_reopen,
            "redundant set_mode(Settings) must not re-announce"
        );

        // 3. Switching away via Settings tab clears transient error; switching back announces once.
        window.click("global-hotkey-record-btn", cx);
        window.render_frame(cx);
        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().global_shortcut_conflict.is_some());

        window.click("settings-nav-General", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx).state().global_shortcut_conflict.is_none(),
            "switching Settings tab must clear transient global_shortcut_conflict"
        );
        window.click("settings-nav-Keybindings", cx);
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert!(
            assertive.contains("Global shortcut conflict") && assertive.contains("New Window"),
            "expected tab switch to Keybindings to announce conflict, got {assertive}"
        );
        let after_tab_switch = view
            .read(cx)
            .state()
            .assertive_announcements
            .region_text()
            .to_owned();
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().assertive_announcements.region_text(),
            after_tab_switch
        );

        // 4. Deep link from Chat mode announces once, and deep link from another Settings tab announces once.
        view.update(cx, |v, cx| {
            v.state_mut().settings_tab = SettingsTab::General;
            v.set_mode(AppMode::Chat, window, cx);
        });
        window.render_frame(cx);
        let win_id = view.read(cx).state().window_id;
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::OpenUrlActionRequested {
                    window_id: Some(win_id),
                    action: shale_core::OpenUiAction::OpenSettings {
                        tab: Some(shale_core::SettingsSection::Keybindings),
                    },
                },
                window,
                cx,
            );
        });
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Keybindings);
        assert!(
            assertive.contains("Global shortcut conflict") && assertive.contains("New Window"),
            "expected deep link from Chat to announce conflict, got {assertive}"
        );
        let after_deep_link = view
            .read(cx)
            .state()
            .assertive_announcements
            .region_text()
            .to_owned();
        assert_ne!(after_deep_link, after_tab_switch);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().assertive_announcements.region_text(),
            after_deep_link
        );

        // Deep link from Settings → General to Keybindings also announces once.
        window.click("settings-nav-General", cx);
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::OpenUrlActionRequested {
                    window_id: Some(win_id),
                    action: shale_core::OpenUiAction::OpenSettings {
                        tab: Some(shale_core::SettingsSection::Keybindings),
                    },
                },
                window,
                cx,
            );
        });
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert!(
            assertive.contains("Global shortcut conflict") && assertive.contains("New Window"),
            "expected deep link from General tab to announce conflict, got {assertive}"
        );
        let after_in_settings_deep_link = view
            .read(cx)
            .state()
            .assertive_announcements
            .region_text()
            .to_owned();
        assert_ne!(after_in_settings_deep_link, after_deep_link);

        // 5. Live OS hotkey error is preserved when leaving Keybindings and announced on re-entry.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::GlobalHotkeyStatusUpdated {
                    status: shale_core::GlobalHotkeyStatus {
                        state: shale_core::GlobalHotkeyState::Error,
                        backend: "X11".into(),
                        shortcut: "Alt+Shift+Q".into(),
                        portal_trigger_description: None,
                        diagnostic: Some("OS hotkey grab failed".into()),
                        fallback_instructions: None,
                    },
                },
                window,
                cx,
            );
        });
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert!(assertive.contains("OS hotkey grab failed"), "{assertive}");
        let after_os_err = view
            .read(cx)
            .state()
            .assertive_announcements
            .region_text()
            .to_owned();

        window.click("settings-nav-General", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().global_shortcut_conflict.as_deref(),
            Some("OS hotkey grab failed"),
            "live OS hotkey error must stay intact when switching tabs"
        );
        window.click("settings-nav-Keybindings", cx);
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert!(assertive.contains("OS hotkey grab failed"), "{assertive}");
        let after_reenter_os_err = view
            .read(cx)
            .state()
            .assertive_announcements
            .region_text()
            .to_owned();
        assert_ne!(
            after_reenter_os_err, after_os_err,
            "re-entering Keybindings must announce persistent OS error banner"
        );
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().assertive_announcements.region_text(),
            after_reenter_os_err,
            "no duplicate OS error announcement on next frame"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_987_inspector_request_snapshot_suppressed_when_hidden_or_switched(
    cx: &mut TestAppContext,
) {
    let conv = Conversation::new("Inspector hidden gating");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let m1 = Message::assistant(
        conv_id,
        None,
        ProviderKind::OpenAi,
        "gpt-5.4",
        "First reply",
        MessageStatus::Complete,
    );
    let m1_id = m1.id;
    let m2 = Message::assistant(
        conv_id,
        Some(m1_id),
        ProviderKind::OpenAi,
        "gpt-5.4",
        "Second reply",
        MessageStatus::Complete,
    );
    let m2_id = m2.id;
    let _ = tree.insert_message(m1);
    let _ = tree.insert_message(m2);

    let sample_snapshot = || shale_core::MessageRequestSnapshot {
        provider: ProviderKind::OpenAi,
        model: "gpt-5.4".into(),
        params: ModelParams::default(),
        system_prompt: None,
        native_web_search: false,
        supports_vision: false,
        image_output: None,
        discovered_max_output_tokens: None,
        num_ctx: None,
        tools_rejected: false,
        captured_at: chrono::Utc::now(),
        rounds: Vec::new(),
        omitted_rounds: 0,
        truncated: false,
    };

    let mut state = demo_showcase_state();
    state.active_tree = Some(tree);
    state.inspector_collapsed = false;
    state.inspector_tab = shale_ui::state::InspectorTab::Overview;
    state.inspected_message_id = Some(m1_id);
    let (handle, view, _commands) = mount_window(cx, state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let win_id = view.read(cx).state().window_id;

        // 1. Switching away from Request tab before next frame cancels Loading and suppresses arrival.
        view.update(cx, |v, cx| {
            v.set_inspector_tab(shale_ui::state::InspectorTab::Request, window, cx);
            v.set_inspector_tab(shale_ui::state::InspectorTab::Overview, window, cx);
        });
        let seq1 = view.read(cx).state().inspected_request_seq;
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            !polite.contains("Loading request snapshot"),
            "switching off Request tab must cancel pending loading: {polite}"
        );
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::MessageRequestLoaded {
                    window_id: win_id,
                    request_seq: seq1,
                    conversation_id: conv_id,
                    message_id: m1_id,
                    snapshot: Some(Box::new(sample_snapshot())),
                },
                window,
                cx,
            );
        });
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            !polite.contains("Request snapshot loaded"),
            "snapshot arriving while on Overview tab must stay silent: {polite}"
        );

        // 2. Collapsing Inspector while request is in flight cancels Loading and suppresses arrival.
        view.update(cx, |v, cx| {
            v.select_inspected_message(m2_id, shale_ui::state::InspectorTab::Request, window, cx);
            v.toggle_inspector(window, cx);
        });
        assert!(view.read(cx).state().inspector_collapsed);
        let seq2 = view.read(cx).state().inspected_request_seq;
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            !polite.contains("Loading request snapshot"),
            "collapsing Inspector must cancel pending loading: {polite}"
        );
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::MessageRequestLoaded {
                    window_id: win_id,
                    request_seq: seq2,
                    conversation_id: conv_id,
                    message_id: m2_id,
                    snapshot: None,
                },
                window,
                cx,
            );
        });
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            !polite.contains("No request snapshot recorded"),
            "snapshot arriving while Inspector collapsed must stay silent: {polite}"
        );

        // 3. Leaving Chat mode for Settings cancels Loading and suppresses arrival.
        view.update(cx, |v, cx| {
            v.state_mut().inspected_request_state = shale_ui::state::InspectedRequestState::Idle;
            v.select_inspected_message(m1_id, shale_ui::state::InspectorTab::Request, window, cx);
            v.set_mode(AppMode::Settings, window, cx);
        });
        let seq3 = view.read(cx).state().inspected_request_seq;
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            !polite.contains("Loading request snapshot"),
            "leaving Chat mode must cancel pending loading: {polite}"
        );
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::MessageRequestLoaded {
                    window_id: win_id,
                    request_seq: seq3,
                    conversation_id: conv_id,
                    message_id: m1_id,
                    snapshot: Some(Box::new(sample_snapshot())),
                },
                window,
                cx,
            );
        });
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            !polite.contains("Request snapshot loaded"),
            "snapshot arriving in Settings mode must stay silent: {polite}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_987_sidebar_bulk_pin_and_folder_move_announce_to_live_region(cx: &mut TestAppContext) {
    use gpui_kit::InputEvent as _;

    let now = chrono::Utc::now();
    let make_conv = |title: &str| shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: title.into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: now,
        updated_at: now,
        message_count: 1,
        preview: None,
    };
    let folder = shale_core::Folder::new("Work", 0);
    let mut state = demo_showcase_state();
    state.folders = vec![folder];
    state.conversations = vec![make_conv("Alpha"), make_conv("Beta"), make_conv("Gamma")];
    let (handle, _view, _commands) = mount_window(cx, state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let click_with_mods = |id: &'static str,
                               modifiers: gpui_kit::Modifiers,
                               window: &mut gpui_kit::Window,
                               cx: &mut gpui_kit::App| {
            let pos = window.find(id).bounds().center();
            window.dispatch_event(
                gpui_kit::MouseDownEvent {
                    button: gpui_kit::MouseButton::Left,
                    position: pos,
                    modifiers,
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                gpui_kit::MouseUpEvent {
                    button: gpui_kit::MouseButton::Left,
                    position: pos,
                    modifiers,
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
        };
        let cmd_mod = gpui_kit::Modifiers {
            platform: true,
            ..Default::default()
        };

        // 1. Bulk pin 2 chats announces pinned count without Selection cleared.
        click_with_mods("sidebar-thread-0", cmd_mod, window, cx);
        window.render_frame(cx);
        click_with_mods("sidebar-thread-1", cmd_mod, window, cx);
        window.render_frame(cx);
        window.click("sidebar-bulk-pin", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Pinned 2 chats"),
            "expected bulk pin announcement, got {polite}"
        );
        assert!(!polite.contains("Selection cleared"), "{polite}");

        // 2. Bulk unpin the 2 pinned chats announces unpinned count.
        click_with_mods("sidebar-thread-0", cmd_mod, window, cx);
        window.render_frame(cx);
        click_with_mods("sidebar-thread-1", cmd_mod, window, cx);
        window.render_frame(cx);
        window.click("sidebar-bulk-pin", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Unpinned 2 chats"),
            "expected bulk unpin announcement, got {polite}"
        );
        assert!(!polite.contains("Selection cleared"), "{polite}");

        // 3. Bulk move 2 chats to folder "Work" announces folder move outcome.
        click_with_mods("sidebar-thread-0", cmd_mod, window, cx);
        window.render_frame(cx);
        click_with_mods("sidebar-thread-1", cmd_mod, window, cx);
        window.render_frame(cx);
        window.click("sidebar-bulk-move", cx);
        window.render_frame(cx);
        window.click("sidebar-bulk-folder-0", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Moved 2 chats to Work"),
            "expected bulk folder move announcement, got {polite}"
        );
        assert!(!polite.contains("Selection cleared"), "{polite}");

        // 4. Bulk unfile 2 chats from folder "Work" announces removal from folder.
        click_with_mods("sidebar-thread-0", cmd_mod, window, cx);
        window.render_frame(cx);
        click_with_mods("sidebar-thread-1", cmd_mod, window, cx);
        window.render_frame(cx);
        window.click("sidebar-bulk-move", cx);
        window.render_frame(cx);
        window.click("sidebar-bulk-unfile", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Removed 2 chats from folder"),
            "expected bulk unfile announcement, got {polite}"
        );
        assert!(!polite.contains("Selection cleared"), "{polite}");

        // 5. No-op bulk unfile on already-unfiled chats announces Selection cleared instead of silence.
        click_with_mods("sidebar-thread-0", cmd_mod, window, cx);
        window.render_frame(cx);
        click_with_mods("sidebar-thread-1", cmd_mod, window, cx);
        window.render_frame(cx);
        window.click("sidebar-bulk-move", cx);
        window.render_frame(cx);
        window.click("sidebar-bulk-unfile", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Selection cleared"),
            "no-op bulk unfile must announce Selection cleared, got {polite}"
        );
        assert!(!polite.contains("Removed"), "{polite}");
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_987_command_palette_actions_and_shortcut_reset_conflict_announce(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.inspector_collapsed = true;
    state.inspector_tab = shale_ui::state::InspectorTab::Overview;
    state.sidebar_collapsed = false;
    let (handle, view, _commands) = mount_window(cx, state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. OpenInspectorRequestTab expands collapsed Inspector and announces Inspector: Request.
        view.update(cx, |v, cx| v.open_inspector_request_tab(window, cx));
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Inspector: Request"),
            "expected Inspector: Request announcement from open_inspector_request_tab, got {polite}"
        );
        let after_open = view
            .read(cx)
            .state()
            .polite_announcements
            .region_text()
            .to_owned();

        // Re-invoking when already open on Request tab does not re-announce the tab switch.
        view.update(cx, |v, cx| v.open_inspector_request_tab(window, cx));
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().polite_announcements.region_text(),
            after_open,
            "no-op open_inspector_request_tab must not re-announce tab"
        );

        // 2. Archive / unarchive active chat via Command Palette emits localized announcements.
        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        let palette_input = view.read(cx).palette_input().clone();
        palette_input.update(cx, |s, cx| {
            s.set_value("Archive / unarchive active chat", window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Archived 1 chat"),
            "expected localized archive announcement, got {polite}"
        );

        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        palette_input.update(cx, |s, cx| {
            s.set_value("Archive / unarchive active chat", window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("Unarchived 1 chat"),
            "expected localized unarchive announcement, got {polite}"
        );

        // 3. Select all visible chats via Command Palette announces once and does not spam on no-op.
        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        palette_input.update(cx, |s, cx| {
            s.set_value("Select all visible chats", window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        let polite = live_region_node_json("shale-status-announcer", window, cx);
        assert!(
            polite.contains("chats selected") || polite.contains("chat selected"),
            "expected localized selection count announcement, got {polite}"
        );
        let after_select_all = view
            .read(cx)
            .state()
            .polite_announcements
            .region_text()
            .to_owned();

        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        palette_input.update(cx, |s, cx| {
            s.set_value("Select all visible chats", window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().polite_announcements.region_text(),
            after_select_all,
            "no-op Select all visible chats must not re-announce"
        );

        // 4. Resetting an unbound shortcut whose default chord was claimed by another action
        //    emits an ASSERTIVE in-app shortcut conflict announcement.
        view.update(cx, |v, cx| {
            v.state_mut().settings_tab = SettingsTab::Keybindings;
            v.set_mode(AppMode::Settings, window, cx);
        });
        window.render_frame(cx);

        scroll_settings_until_visible(window, "keybinding-unbind-shale::ToggleInspector", cx);
        window.click("keybinding-unbind-shale::ToggleInspector", cx);
        window.render_frame(cx);

        scroll_settings_until_visible(
            window,
            "keybinding-record-shale::OpenInspectorRequestTab",
            cx,
        );
        window.click("keybinding-record-shale::OpenInspectorRequestTab", cx);
        window.render_frame(cx);
        window.press(&mod_shortcut("i"), cx);
        window.render_frame(cx);

        scroll_settings_until_visible(window, "keybinding-reset-shale::ToggleInspector", cx);
        window.click("keybinding-reset-shale::ToggleInspector", cx);
        let assertive = live_region_node_json("shale-error-announcer", window, cx);
        assert!(window.try_find("in-app-hotkey-conflict-banner").is_some());
        assert!(
            assertive.contains("In-app shortcut conflict")
                && assertive.contains("Open Inspector Request tab"),
            "expected assertive conflict announcement when Reset hits claimed default chord, got {assertive}"
        );
    })
    .unwrap();
}
