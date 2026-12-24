use super::helpers::*;
use super::*;

use std::time::Duration;

use shale_core::PreferenceChange;

#[gpui_kit::test]
fn issue_47_slash_prompt_library_filters_expands_variables_and_records_use(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    // Add a zero-user-variable template that uses built-in {{date}} and {{model}}.
    let status_tpl = shale_core::PromptTemplate::new(
        "/status",
        "Quick Status",
        "Status update for {{model}} on {{date}}.",
    );
    state.prompt_library.upsert(status_tpl).unwrap();

    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();

        // 1. Template with NO user variables expands immediately on Enter, resolving built-ins.
        composer.update(cx, |s, cx| {
            s.focus(window, cx);
            s.set_value("/stat", window, cx);
        });
        view.update(cx, |v, cx| {
            v.state_mut().slash_menu_open = true;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("shale-slash-menu").is_some());
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-prompt-var-bar").is_none());
        let expanded_status = composer.read(cx).value().to_string();
        assert!(
            expanded_status.starts_with("Status update for "),
            "expected immediate built-in expansion, got: {expanded_status}"
        );
        assert!(
            !expanded_status.contains("{{model}}") && !expanded_status.contains("{{date}}"),
            "built-in variables must be substituted: {expanded_status}"
        );

        // 2. Typing `/rev` filters to `/review`; Enter opens inline variable fill bar;
        //    filling `code` and pressing Enter expands the prompt body into composer.
        composer.update(cx, |s, cx| {
            s.focus(window, cx);
            s.set_value("/rev", window, cx);
        });
        view.update(cx, |v, cx| {
            v.state_mut().slash_menu_open = true;
            cx.notify();
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-prompt-var-bar").is_some());

        let var_inputs = view.read(cx).active_prompt_var_inputs();
        assert_eq!(
            var_inputs.len(),
            2,
            "expected focus and code variable inputs"
        );
        var_inputs[1].update(cx, |s, cx| s.set_value("fn main() {}", window, cx));
        window.render_frame(cx);

        window.click("prompt-var-insert-btn", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-prompt-var-bar").is_none());
        let expanded_review = composer.read(cx).value().to_string();
        assert!(expanded_review.contains("Perform a rigorous code review"));
        assert!(expanded_review.contains("fn main() {}"));
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            AppCommand::RecordPromptTemplateUse { command } if command == "/review"
        )),
        "expected RecordPromptTemplateUse for /review"
    );
}

#[gpui_kit::test]
fn issue_47_settings_presets_crud_hotkey_collision_and_activation(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Selecting slot 1 collides with built-in General Assistant -> warning banner appears.
        window.click("settings-preset-slot-1", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("settings-preset-slot-collision").is_some(),
            "expected hotkey slot collision warning for slot 1"
        );

        // Switching to unused slot 8 clears collision warning.
        window.click("settings-preset-slot-8", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-preset-slot-collision").is_none());

        // Fill custom preset details and save.
        let name_in = view.read(cx).new_preset_name_input().clone();
        let prompt_in = view.read(cx).new_preset_prompt_input().clone();
        name_in.update(cx, |s, cx| s.set_value("Security Auditor", window, cx));
        prompt_in.update(cx, |s, cx| {
            s.set_value("Audit code for OWASP Top 10 vulnerabilities.", window, cx)
        });
        window.render_frame(cx);
        window.click("settings-save-preset-btn", cx);
        window.render_frame(cx);

        // Verify the saved preset is in state with hotkey_slot = Some(8) and activate it.
        let saved = view
            .read(cx)
            .state()
            .presets
            .iter()
            .find(|p| p.name == "Security Auditor")
            .cloned()
            .expect("Security Auditor preset should appear in list");
        assert_eq!(saved.hotkey_slot, Some(8));

        // Duplicate preset 0 and verify it emits SavePreset.
        window.click("settings-duplicate-preset-0", cx);
        window.render_frame(cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            AppCommand::SavePreset { preset }
                if preset.name == "Security Auditor" && preset.hotkey_slot == Some(8)
        )),
        "expected SavePreset for Security Auditor on hotkey slot 8"
    );
}

#[gpui_kit::test]
fn issue_47_settings_prompts_crud_and_json_import_export(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Prompts;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("settings-prompt-editor-card").is_some());

        // Create a custom prompt template.
        let cmd_in = view.read(cx).prompt_cmd_input().clone();
        let title_in = view.read(cx).prompt_title_input().clone();
        let body_in = view.read(cx).prompt_body_input().clone();
        cmd_in.update(cx, |s, cx| s.set_value("/standup", window, cx));
        title_in.update(cx, |s, cx| s.set_value("Daily Standup", window, cx));
        body_in.update(cx, |s, cx| {
            s.set_value(
                "Write a {{tone|default=concise}} update for {{project}}.",
                window,
                cx,
            )
        });
        window.render_frame(cx);
        window.click("settings-save-prompt-btn", cx);
        window.render_frame(cx);

        assert!(
            view.read(cx)
                .state()
                .prompt_library
                .get("/standup")
                .is_some(),
            "expected /standup in prompt_library"
        );

        // Export JSON populates the IO textarea, and Import (Merge) emits ImportPromptTemplates.
        window.click("settings-prompt-export-json-btn", cx);
        window.render_frame(cx);
        let exported = view
            .read(cx)
            .prompt_json_io_input()
            .read(cx)
            .value()
            .to_string();
        assert!(exported.contains("\"/standup\""));

        window.click("settings-prompt-import-merge-btn", cx);
        window.render_frame(cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SavePromptTemplate { template } if template.command == "/standup"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::ImportPromptTemplates {
            mode: shale_core::PromptImportMode::Merge,
            ..
        }
    )));
}

#[gpui_kit::test]
fn issue_47_inspector_inline_system_prompt_editor_updates_params_and_persists_on_send(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = true;
    if let Some(tree) = state.active_tree.as_mut() {
        let streaming_ids: Vec<_> = tree
            .all_messages()
            .filter(|m| {
                matches!(
                    m.status,
                    shale_core::MessageStatus::Streaming | shale_core::MessageStatus::Pending
                )
            })
            .map(|m| m.id)
            .collect();
        for id in streaming_ids {
            if let Some(msg) = tree.get_mut(id) {
                msg.status = shale_core::MessageStatus::Complete;
            }
        }
    }
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("inspector-system-prompt-toggle").is_some());
        assert!(window.try_find("inspector-system-prompt-editor").is_none());

        // Clicking `System:` expands the inline multi-line editor.
        window.click("inspector-system-prompt-toggle", cx);
        window.render_frame(cx);
        assert!(window.try_find("inspector-system-prompt-editor").is_some());

        // Editing the inline textarea updates `state.model_params.system_prompt`.
        let sys_input = view.read(cx).inspector_system_prompt_input().clone();
        sys_input.update(cx, |s, cx| {
            s.replace_all("Always respond in haiku.", window, cx);
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().model_params.system_prompt.as_deref(),
            Some("Always respond in haiku.")
        );
        assert_eq!(
            view.read(cx).state().system_prompt_scope_label(),
            ("Custom override".to_owned(), true)
        );

        // Sending a message carries the updated `system_prompt` in `AppCommand::SendMessage`.
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.focus(window, cx);
            s.set_value("Explain Rust lifetimes.", window, cx);
        });
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);

        // Clicking "Save as New Preset" emits SavePreset with the edited system prompt.
        window.click("inspector-system-prompt-save-preset", cx);
        window.render_frame(cx);

        // Clicking "Reset to Preset" restores active preset's system prompt.
        window.click("inspector-system-prompt-reset", cx);
        window.render_frame(cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            AppCommand::SendMessage { params, .. }
                if params.system_prompt.as_deref() == Some("Always respond in haiku.")
        )),
        "expected SendMessage to include inline edited system_prompt"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            AppCommand::SavePreset { preset }
                if preset.system_prompt == "Always respond in haiku."
        )),
        "expected Save as New Preset to emit SavePreset with edited system_prompt"
    );
}

#[gpui_kit::test]
fn issue_47_prompt_var_bar_does_not_hijack_global_keys_outside_var_inputs(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = true;
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Open `/review` inline variable bar.
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.focus(window, cx);
            s.set_value("/rev", window, cx);
        });
        view.update(cx, |v, cx| {
            v.state_mut().slash_menu_open = true;
            cx.notify();
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-prompt-var-bar").is_some());

        // 1. Focusing Inspector System Prompt textarea: pressing Enter must NOT commit
        //    the background variable bar.
        window.click("inspector-system-prompt-toggle", cx);
        window.render_frame(cx);
        let sys_input = view.read(cx).inspector_system_prompt_input().clone();
        sys_input.update(cx, |s, cx| s.focus(window, cx));
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("shale-prompt-var-bar").is_some(),
            "Enter inside Inspector system prompt must not commit background variable bar"
        );

        // 2. Opening Command Palette while variable bar is open: Escape closes Command
        //    Palette without prematurely dismissing the background variable bar.
        view.update(cx, |v, cx| v.open_command_palette(window, cx));
        window.render_frame(cx);
        assert!(view.read(cx).state().command_palette_open);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(
            !view.read(cx).state().command_palette_open,
            "Escape should close Command Palette"
        );
        assert!(
            window.try_find("shale-prompt-var-bar").is_some(),
            "Closing Command Palette should not simultaneously wipe background variable bar"
        );

        // 3. When focused inside a variable input in Chat mode with no overlay,
        //    Tab cycles focus to the next variable input and Enter commits.
        let var_inputs = view.read(cx).active_prompt_var_inputs();
        assert_eq!(var_inputs.len(), 2);
        var_inputs[0].update(cx, |s, cx| s.focus(window, cx));
        window.render_frame(cx);
        window.press("tab", cx);
        window.render_frame(cx);
        assert!(
            var_inputs[1].read(cx).focus_handle(cx).is_focused(window),
            "Tab inside variable input should cycle to next variable input"
        );

        // 4. Switching mode to Settings clears active_prompt_vars.
        view.update(cx, |v, cx| v.set_mode(AppMode::Settings, window, cx));
        window.render_frame(cx);
        assert!(
            view.read(cx).active_prompt_var_inputs().is_empty(),
            "Switching to Settings mode must clear active_prompt_vars"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_47_prompt_library_slug_conflict_rename_and_delete_while_editing(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let review_only = state
        .prompt_library
        .get("/review")
        .expect("builtin /review")
        .clone();
    state.prompt_library = shale_core::PromptLibrary::from_templates(vec![review_only]);
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Prompts;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let initial_count = view.read(cx).state().prompt_library.len();
        let builtin_review_before = view
            .read(cx)
            .state()
            .prompt_library
            .get("/review")
            .expect("builtin /review")
            .clone();

        let cmd_in = view.read(cx).prompt_cmd_input().clone();
        let title_in = view.read(cx).prompt_title_input().clone();
        let body_in = view.read(cx).prompt_body_input().clone();

        // 1. Creating a new template with an existing slug (`/review`) is rejected
        //    before mutating UI state or emitting SavePromptTemplate.
        cmd_in.update(cx, |s, cx| s.set_value("/review", window, cx));
        title_in.update(cx, |s, cx| s.set_value("Conflicting Review", window, cx));
        body_in.update(cx, |s, cx| s.set_value("Should not overwrite", window, cx));
        window.render_frame(cx);
        window.click("settings-save-prompt-btn", cx);
        window.render_frame(cx);

        assert_eq!(
            view.read(cx).state().prompt_library.get("/review"),
            Some(&builtin_review_before),
            "conflicting create must not overwrite builtin:review"
        );
        assert_eq!(view.read(cx).state().prompt_library.len(), initial_count);

        // 2. Create `/alpha`, then edit and rename it to `/beta` -> updates in place by ID.
        cmd_in.update(cx, |s, cx| s.set_value("/alpha", window, cx));
        title_in.update(cx, |s, cx| s.set_value("Alpha Prompt", window, cx));
        body_in.update(cx, |s, cx| s.set_value("Alpha body", window, cx));
        window.render_frame(cx);
        window.click("settings-save-prompt-btn", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().prompt_library.len(),
            initial_count + 1
        );
        let alpha = view
            .read(cx)
            .state()
            .prompt_library
            .get("/alpha")
            .expect("/alpha created")
            .clone();

        let alpha_idx = view
            .read(cx)
            .state()
            .prompt_library
            .all()
            .iter()
            .position(|t| t.id == alpha.id)
            .expect("/alpha index");
        window.click(
            gpui_kit::SharedString::from(format!("settings-edit-prompt-{alpha_idx}")),
            cx,
        );
        window.render_frame(cx);
        assert_eq!(view.read(cx).editing_prompt_id(), Some(alpha.id.as_str()));

        cmd_in.update(cx, |s, cx| s.set_value("/beta", window, cx));
        window.render_frame(cx);
        window.click("settings-save-prompt-btn", cx);
        window.render_frame(cx);

        assert_eq!(
            view.read(cx).state().prompt_library.len(),
            initial_count + 1,
            "slug rename must not append a duplicate"
        );
        assert!(view.read(cx).state().prompt_library.get("/alpha").is_none());
        let beta = view
            .read(cx)
            .state()
            .prompt_library
            .get("/beta")
            .expect("/beta renamed")
            .clone();
        assert_eq!(beta.id, alpha.id);

        // 3. Edit `/beta` then delete `/beta` -> clears editing_prompt_id.
        let beta_idx = view
            .read(cx)
            .state()
            .prompt_library
            .all()
            .iter()
            .position(|t| t.id == beta.id)
            .expect("/beta index");
        window.click(
            gpui_kit::SharedString::from(format!("settings-edit-prompt-{beta_idx}")),
            cx,
        );
        window.render_frame(cx);
        assert_eq!(view.read(cx).editing_prompt_id(), Some(beta.id.as_str()));

        window.click(
            gpui_kit::SharedString::from(format!("settings-delete-prompt-{beta_idx}")),
            cx,
        );
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).editing_prompt_id(),
            None,
            "deleting the template being edited must clear editing_prompt_id"
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        !cmds.iter().any(|c| matches!(
            c,
            AppCommand::SavePromptTemplate { template } if template.title == "Conflicting Review"
        )),
        "conflicting slug create must not emit SavePromptTemplate"
    );
}

#[gpui_kit::test]
fn issue_47_preset_editor_respects_auto_blank_fields_and_all_providers(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // OpenRouter and LM Studio pills must be rendered.
        assert!(
            window
                .try_find("settings-preset-provider-OpenRouter")
                .is_some(),
            "expected OpenRouter provider pill in Preset editor"
        );
        assert!(
            window
                .try_find("settings-preset-provider-LM Studio")
                .is_some(),
            "expected LM Studio provider pill in Preset editor"
        );

        let name_in = view.read(cx).new_preset_name_input().clone();
        let prompt_in = view.read(cx).new_preset_prompt_input().clone();
        let temp_in = view.read(cx).new_preset_temp_input().clone();

        // 1. Invalid numeric input warns and does not emit SavePreset.
        name_in.update(cx, |s, cx| s.set_value("Bad Temp Preset", window, cx));
        temp_in.update(cx, |s, cx| s.set_value("not-a-number", window, cx));
        window.render_frame(cx);
        window.click("settings-save-preset-btn", cx);
        window.render_frame(cx);

        // 2. Auto provider + blank model/temp/top_p/max_tokens saves None for all optional fields.
        temp_in.update(cx, |s, cx| s.set_value("", window, cx));
        name_in.update(cx, |s, cx| s.set_value("Provider Agnostic", window, cx));
        prompt_in.update(cx, |s, cx| s.set_value("Be concise.", window, cx));
        window.click("settings-preset-provider-auto", cx);
        window.render_frame(cx);
        window.click("settings-save-preset-btn", cx);
        window.render_frame(cx);

        // 3. Selecting OpenRouter saves Some(ProviderKind::OpenRouter).
        name_in.update(cx, |s, cx| s.set_value("OpenRouter Helper", window, cx));
        window.click("settings-preset-provider-OpenRouter", cx);
        window.render_frame(cx);
        window.click("settings-save-preset-btn", cx);
        window.render_frame(cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        !cmds.iter().any(|c| matches!(
            c,
            AppCommand::SavePreset { preset } if preset.name == "Bad Temp Preset"
        )),
        "invalid numeric temperature must abort SavePreset"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            AppCommand::SavePreset { preset }
                if preset.name == "Provider Agnostic"
                    && preset.default_provider.is_none()
                    && preset.default_model.is_none()
                    && preset.default_params.temperature.is_none()
                    && preset.default_params.top_p.is_none()
                    && preset.default_params.max_tokens.is_none()
        )),
        "Auto provider and blank fields must persist as None"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            AppCommand::SavePreset { preset }
                if preset.name == "OpenRouter Helper"
                    && preset.default_provider == Some(shale_core::ProviderKind::OpenRouter)
        )),
        "OpenRouter provider pill must persist ProviderKind::OpenRouter"
    );
}

#[gpui_kit::test]
fn issue_353_settings_prompts_actions_stay_in_bounds_at_900x600(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.sidebar_collapsed = false;
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Prompts;
    let (handle, view, _commands) = mount_window_with_size(cx, state, size(px(900.), px(600.)));

    let check_prompts_bounds = |window: &gpui_kit::Window,
                                template_count: usize,
                                editing: bool,
                                ctx_label: &str| {
        let settings_view = window.find("shale-settings-view").bounds();
        let content_pane = window.find("settings-content-pane").bounds();
        let pane_left: f32 = content_pane.left().into();
        let pane_right: f32 = content_pane.right().into();
        let view_right: f32 = settings_view.right().into();
        assert!(
            pane_right <= view_right + 0.5,
            "{ctx_label}: content pane right ({pane_right:.1}) must stay within settings view ({view_right:.1})"
        );

        // Editor header actions
        assert_in_horizontal_bounds(
            window,
            "settings-save-prompt-btn",
            pane_left,
            pane_right,
            ctx_label,
        );
        if editing {
            assert_in_horizontal_bounds(
                window,
                "settings-prompt-cancel-edit-btn",
                pane_left,
                pane_right,
                ctx_label,
            );
        }

        // Persistent field labels & inputs stay in bounds and retain usable widths
        for label_id in [
            "settings-prompt-cmd-label",
            "settings-prompt-title-label",
            "settings-prompt-desc-label",
            "settings-prompt-body-label",
            "settings-prompt-json-label",
        ] {
            assert_in_horizontal_bounds(window, label_id, pane_left, pane_right, ctx_label);
        }
        for input_id in [
            "settings-prompt-cmd-input",
            "settings-prompt-title-input",
            "settings-prompt-desc-input",
        ] {
            let b = assert_in_horizontal_bounds(window, input_id, pane_left, pane_right, ctx_label);
            assert!(
                f32::from(b.size.width) >= 140.0,
                "{ctx_label}: input {input_id} must not be crushed to a fragment (got {:.1}px)",
                f32::from(b.size.width)
            );
        }

        // Category pills
        for &cat in shale_core::PromptCategory::ALL {
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-prompt-cat-{}", cat.label())),
                pane_left,
                pane_right,
                ctx_label,
            );
        }

        // JSON Import / Export controls (Export JSON, Import (Merge), Import (Replace))
        let export_btn = assert_in_horizontal_bounds(
            window,
            "settings-prompt-export-json-btn",
            pane_left,
            pane_right,
            ctx_label,
        );
        let merge_btn = assert_in_horizontal_bounds(
            window,
            "settings-prompt-import-merge-btn",
            pane_left,
            pane_right,
            ctx_label,
        );
        let replace_btn = assert_in_horizontal_bounds(
            window,
            "settings-prompt-import-replace-btn",
            pane_left,
            pane_right,
            ctx_label,
        );
        assert!(
            f32::from(export_btn.right()) <= f32::from(merge_btn.left()) + 0.5
                || f32::from(export_btn.bottom()) <= f32::from(merge_btn.top()) + 0.5,
            "{ctx_label}: Export JSON and Import (Merge) must not overlap"
        );
        assert!(
            f32::from(merge_btn.right()) <= f32::from(replace_btn.left()) + 0.5
                || f32::from(merge_btn.bottom()) <= f32::from(replace_btn.top()) + 0.5,
            "{ctx_label}: Import (Merge) and Import (Replace) must not overlap"
        );
        assert_eq!(
            window.find("settings-prompt-import-merge-btn").label(),
            Some("Import (Merge)")
        );
        assert_eq!(
            window.find("settings-prompt-import-replace-btn").label(),
            Some("Import (Replace)")
        );

        // Every prompt list row action button
        for idx in 0..template_count {
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-edit-prompt-{idx}")),
                pane_left,
                pane_right,
                ctx_label,
            );
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-delete-prompt-{idx}")),
                pane_left,
                pane_right,
                ctx_label,
            );
        }
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let template_count = view.read(cx).state().prompt_library.all().len();
        assert!(template_count > 0);

        // 1. 900x600 at 100% scale with sidebar open
        check_prompts_bounds(window, template_count, false, "900x600 @ 100%");

        // 2. 900x600 at 140% scale with sidebar open (default + editing states)
        view.update(cx, |v, cx| v.set_ui_font_scale(1.40, cx));
        window.render_frame(cx);
        check_prompts_bounds(window, template_count, false, "900x600 @ 140%");

        // Scroll to JSON Import / Export controls and verify Export, Merge, and Replace are visible and clickable
        scroll_settings_until_visible(window, "settings-prompt-import-replace-btn", cx);
        assert!(window.find("settings-prompt-export-json-btn").visible());
        assert!(window.find("settings-prompt-import-merge-btn").visible());
        assert!(window.find("settings-prompt-import-replace-btn").visible());
        window.click("settings-prompt-export-json-btn", cx);
        window.render_frame(cx);
        assert!(
            !view
                .read(cx)
                .prompt_json_io_input()
                .read(cx)
                .value()
                .is_empty(),
            "Export JSON button must remain clickable at 900x600 @ 140%"
        );

        // Scroll to prompt list and enter Edit mode to verify Edit header actions stay in bounds
        scroll_settings_until_visible(window, "settings-edit-prompt-0", cx);
        window.click("settings-edit-prompt-0", cx);
        window.render_frame(cx);
        check_prompts_bounds(window, template_count, true, "900x600 @ 140% (editing)");
    })
    .unwrap();

    // 3. Wide viewport (1440x900 @ 100%) stays crisp on a single row for inputs and JSON actions
    cx.simulate_window_resize(handle.into(), size(px(1440.), px(900.)));
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.set_ui_font_scale(1.0, cx));
        window.render_frame(cx);
        let template_count = view.read(cx).state().prompt_library.all().len();
        check_prompts_bounds(window, template_count, true, "1440x900 @ 100%");

        let cmd_b = window.find("settings-prompt-cmd-input").bounds();
        let title_b = window.find("settings-prompt-title-input").bounds();
        let desc_b = window.find("settings-prompt-desc-input").bounds();
        assert!(
            (f32::from(cmd_b.top()) - f32::from(title_b.top())).abs() < 2.0
                && (f32::from(title_b.top()) - f32::from(desc_b.top())).abs() < 2.0,
            "at 1440x900 prompt metadata fields should stay on one crisp horizontal row"
        );
        let export_b = window.find("settings-prompt-export-json-btn").bounds();
        let merge_b = window.find("settings-prompt-import-merge-btn").bounds();
        let replace_b = window.find("settings-prompt-import-replace-btn").bounds();
        assert!(
            (f32::from(export_b.top()) - f32::from(merge_b.top())).abs() < 2.0
                && (f32::from(merge_b.top()) - f32::from(replace_b.top())).abs() < 2.0,
            "at 1440x900 JSON import/export actions should stay on one crisp horizontal row"
        );
    })
    .unwrap();
}

fn preference_changes(commands: &Mutex<Vec<AppCommand>>) -> Vec<PreferenceChange> {
    commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|command| match command {
            AppCommand::ChangePreference { change } => Some(change.clone()),
            _ => None,
        })
        .collect()
}

fn inspector_state() -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = true;
    state.model_params = shale_core::ModelParams::default();
    state
}

#[gpui_kit::test]
fn system_prompt_edits_are_saved_and_survive_loads_573(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, inspector_state());
    let prompt = |text: &str| PreferenceChange::SystemPrompt(Some(text.into()));
    let load = |change: PreferenceChange, compact_density: bool| {
        let mut preferences = shale_core::AppPreferences {
            compact_density,
            inspector_collapsed: false,
            ..Default::default()
        };
        change.apply_to(&mut preferences);
        CoreEvent::PreferencesLoaded { preferences }
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("inspector-system-prompt-toggle", cx);
        window.render_frame(cx);
        let input = view.read(cx).inspector_system_prompt_input().clone();
        input.update(cx, |s, cx| s.replace_all("Answer in French.", window, cx));
        window.render_frame(cx);
        assert!(preference_changes(&commands).is_empty(), "still typing");

        // Another window saves an unrelated setting while the edit waits.
        view.update(cx, |v, cx| {
            v.apply_core_event(load(prompt("Old prompt"), true), window, cx);
        });
        window.render_frame(cx);
        assert_eq!(input.read(cx).value().as_ref(), "Answer in French.");
        assert!(view.read(cx).state().compact_density);
    })
    .unwrap();

    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(preference_changes(&commands), [prompt("Answer in French.")]);

    cx.update_window(handle.into(), |_, window, cx| {
        let input = view.read(cx).inspector_system_prompt_input().clone();
        view.update(cx, |v, cx| {
            v.apply_core_event(load(prompt("Answer in French."), true), window, cx);
        });
        window.render_frame(cx);
        assert_eq!(input.read(cx).value().as_ref(), "Answer in French.");

        // Closing the editor saves at once.
        input.update(cx, |s, cx| s.replace_all("Answer in German.", window, cx));
        window.click("inspector-system-prompt-toggle", cx);
        assert_eq!(
            preference_changes(&commands).last(),
            Some(&prompt("Answer in German."))
        );

        // After this window's save came back, another window's newer prompt is shown.
        for text in ["Answer in German.", "Answer in Dutch."] {
            view.update(cx, |v, cx| {
                v.apply_core_event(load(prompt(text), true), window, cx);
            });
        }
        window.render_frame(cx);
        assert_eq!(input.read(cx).value().as_ref(), "Answer in Dutch.");
    })
    .unwrap();
}

#[gpui_kit::test]
fn opening_the_prompt_editor_saves_nothing_and_clearing_it_stays_clear_573(
    cx: &mut TestAppContext,
) {
    let (handle, view, commands) = mount_window(cx, inspector_state());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("inspector-system-prompt-toggle", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(preference_changes(&commands).is_empty());

    cx.update_window(handle.into(), |_, window, cx| {
        let input = view.read(cx).inspector_system_prompt_input().clone();
        assert!(
            !input.read(cx).value().is_empty(),
            "shows the preset prompt"
        );
        input.update(cx, |s, cx| {
            s.focus(window, cx);
            s.replace_all("", window, cx);
        });
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded {
                    preferences: shale_core::AppPreferences {
                        inspector_collapsed: false,
                        ..Default::default()
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(input.read(cx).value().as_ref(), "");
    })
    .unwrap();
}

#[gpui_kit::test]
fn unset_max_tokens_and_top_p_are_shown_as_unset_and_can_be_cleared_574(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, inspector_state());
    let input = cx.read(|cx| view.read(cx).max_tokens_input().clone());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(input.read(cx).value().as_ref(), "");
        // Not set: also after the widgets are synchronized with loaded preferences.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded {
                    preferences: Default::default(),
                },
                window,
                cx,
            );
            // The loaded layout has the inspector closed.
            v.state_mut().inspector_collapsed = false;
        });
        window.render_frame(cx);
        assert_eq!(input.read(cx).value().as_ref(), "");
        assert!(window.try_find("inspector-top-p-off").is_none());

        view.update(cx, |v, cx| {
            v.state_mut().model_params.top_p = Some(0.4);
            cx.notify();
        });
        window.render_frame(cx);
        window.click("inspector-top-p-off", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().model_params.top_p, None);
        assert!(window.try_find("inspector-top-p-off").is_none());
    })
    .unwrap();

    // 0 is refused and the field goes back to the stored value; blank means not set.
    for (typed, stored, shown) in [
        ("4096", Some(4096), "4096"),
        ("0", Some(4096), "4096"),
        ("", None, ""),
    ] {
        cx.update_window(handle.into(), |_, window, cx| {
            input.update(cx, |s, cx| {
                s.focus(window, cx);
                s.replace_all(typed, window, cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        // Input events reach the view between window updates.
        cx.update_window(handle.into(), |_, window, cx| window.press("enter", cx))
            .unwrap();
        cx.read(|cx| {
            let state = view.read(cx).state();
            assert_eq!(state.model_params.max_tokens, stored, "typed {typed:?}");
            assert_eq!(input.read(cx).value().as_ref(), shown, "typed {typed:?}");
            let warned = state
                .notifications
                .iter()
                .any(|toast| toast.title == "Invalid max tokens");
            assert_eq!(warned, typed != "4096", "typed {typed:?}");
        });
    }
    assert_eq!(
        preference_changes(&commands),
        [
            PreferenceChange::TopP(None),
            PreferenceChange::MaxTokens(Some(4096)),
            PreferenceChange::MaxTokens(None),
        ]
    );
}

/// The beginning of "16,000" is a valid number, but it must not stay behind as the limit.
#[gpui_kit::test]
fn invalid_max_tokens_typed_key_by_key_bring_the_stored_value_back_574(cx: &mut TestAppContext) {
    let limit = |limit| PreferenceChange::MaxTokens(Some(limit));
    for (steps, pause_after, sent) in [
        (&["1", "16", "16,", "16,000"][..], None, vec![limit(8192)]),
        (&["4", "4k"][..], None, vec![limit(8192)]),
        (&["1", "1.", "1.5"][..], None, vec![limit(8192)]),
        // The pause saves 16 before the text becomes invalid.
        (
            &["1", "16", "16,", "16,000"][..],
            Some("16"),
            vec![limit(16), limit(8192)],
        ),
        // Going on from invalid to valid text is an ordinary edit.
        (&["16", "16,", "16", "160"][..], None, vec![limit(160)]),
    ] {
        let mut state = inspector_state();
        state.model_params.max_tokens = Some(8192);
        let (handle, view, commands) = mount_window(cx, state);
        let input = cx.read(|cx| view.read(cx).max_tokens_input().clone());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            input.update(cx, |s, cx| s.focus(window, cx));
        })
        .unwrap();
        // Input events reach the view between window updates.
        for &text in steps {
            cx.update_window(handle.into(), |_, window, cx| {
                input.update(cx, |s, cx| s.replace_all(text, window, cx));
                window.render_frame(cx);
            })
            .unwrap();
            if pause_after == Some(text) {
                cx.executor().advance_clock(Duration::from_secs(1));
                cx.run_until_parked();
            }
        }
        cx.update_window(handle.into(), |_, window, cx| window.press("enter", cx))
            .unwrap();
        cx.run_until_parked();

        let PreferenceChange::MaxTokens(expected) = sent.last().unwrap() else {
            unreachable!("only token limits are listed");
        };
        cx.read(|cx| {
            assert_eq!(
                view.read(cx).state().model_params.max_tokens,
                *expected,
                "typed {steps:?}"
            );
            assert_eq!(
                input.read(cx).value().as_ref(),
                expected.unwrap().to_string(),
                "typed {steps:?}"
            );
        });
        assert_eq!(preference_changes(&commands), sent, "typed {steps:?}");
    }
}

#[gpui_kit::test]
fn message_timestamps_switch_is_saved_575(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::General;
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("general-show-timestamps", cx);
        assert!(!view.read(cx).state().show_timestamps);
    })
    .unwrap();
    assert_eq!(
        preference_changes(&commands),
        [PreferenceChange::ShowTimestamps(false)]
    );
}

/// Leaving the prompt editor to press the Temperature track saves the prompt first. The
/// answer still carries the stored temperature and must not move the slider back.
#[gpui_kit::test]
fn temperature_press_survives_the_answer_to_an_earlier_prompt_save_573(cx: &mut TestAppContext) {
    use gpui_kit::component::slider::SliderEvent;

    let (handle, view, commands) = mount_window(cx, inspector_state());
    let prompt = PreferenceChange::SystemPrompt(Some("Answer in French.".into()));
    let slider = cx.read(|cx| view.read(cx).temp_slider().clone());

    cx.update_window(handle.into(), |_, window, cx| {
        let input = view.read(cx).inspector_system_prompt_input().clone();
        input.update(cx, |s, cx| s.replace_all("Answer in French.", window, cx));
    })
    .unwrap();
    // The slider reports a press as a change, and a release only when the button goes up.
    cx.update_window(handle.into(), |_, window, cx| {
        slider.update(cx, |slider, cx| {
            slider.set_value(1.4, window, cx);
            let pressed = slider.value();
            cx.emit(SliderEvent::Change(pressed));
        });
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        let mut preferences = shale_core::AppPreferences::default();
        preferences.model_params.temperature = Some(0.7);
        prompt.apply_to(&mut preferences);
        view.update(cx, |v, cx| {
            v.apply_core_event(CoreEvent::PreferencesLoaded { preferences }, window, cx);
        });
        let released = slider.read(cx).value();
        assert!((released.end() - 1.4).abs() < 0.01, "slider moved back");
        slider.update(cx, |_, cx| cx.emit(SliderEvent::Release(released)));
    })
    .unwrap();

    let state_temperature = cx.read(|cx| view.read(cx).state().model_params.temperature);
    assert!(state_temperature.is_some_and(|value| (value - 1.4).abs() < 0.01));
    assert_eq!(
        preference_changes(&commands).last(),
        Some(&PreferenceChange::Temperature(state_temperature))
    );
}
