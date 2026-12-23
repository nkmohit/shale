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
    tree.insert_message(Message::assistant(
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
        let composer = view.read(cx).composer_input().clone();
        assert!(composer.read(cx).focus_handle(cx).is_focused(window));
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
