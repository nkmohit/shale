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
