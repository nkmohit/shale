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
        window.click("settings-preset-tools-Off", cx);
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
        assert!(!saved.default_params.tools_enabled);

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

        // 4. Settings does not show the variable bar, and Chat then shows it with its text.
        var_inputs[1].update(cx, |s, cx| s.set_value("let a = 1;", window, cx));
        view.update(cx, |v, cx| v.set_mode(AppMode::Settings, window, cx));
        window.render_frame(cx);
        assert!(window.try_find("shale-prompt-var-bar").is_none());
        window.press("escape", cx);
        view.update(cx, |v, cx| v.set_mode(AppMode::Chat, window, cx));
        window.render_frame(cx);
        assert!(window.try_find("shale-prompt-var-bar").is_some());
        let var_inputs = view.read(cx).active_prompt_var_inputs();
        assert_eq!(var_inputs[1].read(cx).value().as_ref(), "let a = 1;");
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
        window.click("delete-confirm-accept", cx);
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

/// Issue #464: a copy of "Local Private" stays local when it is saved, until the user picks a
/// provider that is always hosted.
#[gpui_kit::test]
fn the_preset_editor_keeps_the_local_mark_of_a_copy_until_it_gets_a_hosted_provider(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;
    let mut copy = state
        .presets
        .iter()
        .find(|p| p.id == shale_core::LOCAL_PRIVATE_PRESET_ID)
        .cloned()
        .unwrap();
    copy.id = shale_core::PresetId::new();
    copy.default_params.local_only = true;
    let copy_id = copy.id;
    // First in the list, so that its buttons are in view.
    state.presets.insert(0, copy);
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        for (provider, stays_local) in [("Ollama", true), ("OpenAI", false)] {
            window.render_frame(cx);
            window.click("settings-edit-preset-0", cx);
            window.render_frame(cx);
            window.click(format!("settings-preset-provider-{provider}"), cx);
            window.render_frame(cx);
            window.click("settings-save-preset-btn", cx);
            window.render_frame(cx);
            let saved = &view.read(cx).state().presets[0];
            assert_eq!(saved.id, copy_id);
            assert_eq!(saved.default_provider.unwrap().display_name(), provider);
            assert_eq!(saved.default_params.local_only, stays_local, "{provider}");
        }
    })
    .unwrap();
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

/// Issue #464: choices made in an open chat are saved on that chat, `/system` edits do
/// not leak into other chats, and a chat whose endpoint is gone is not rerouted.
#[gpui_kit::test]
fn chat_selection_is_saved_per_conversation_and_never_rerouted(cx: &mut TestAppContext) {
    let mut other = shale_core::ConversationTree::new(shale_core::Conversation::new("Other"));
    let other_id = other.conversation().id;
    other.conversation_mut().model_binding = Some(shale_core::ModelBinding {
        provider_id: Some(shale_core::ProviderId::new()),
        provider: ProviderKind::OpenAiCompatible,
        model_id: "removed-local-model".into(),
        endpoint: None,
        scanned_url: None,
        chosen_by_user: true,
    });
    other.conversation_mut().model_params = Some(ModelParams::default());

    let mut state = demo_showcase_state();
    state.providers_loaded = true;
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = true;
    let first_id = state.active_tree.as_ref().unwrap().conversation().id;
    let default_model = state.active_model_id.clone();
    let default_prompt = state.model_params.system_prompt.clone();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // An unsent system prompt edit is saved on its own chat when another chat opens.
        window.click("inspector-system-prompt-toggle", cx);
        window.render_frame(cx);
        let sys_input = view.read(cx).inspector_system_prompt_input().clone();
        sys_input.update(cx, |s, cx| s.replace_all("Only in this chat.", window, cx));
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(other),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            commands.lock().unwrap().iter().any(|c| matches!(
                c,
                AppCommand::SetConversationSelection { conversation_id, params, .. }
                    if *conversation_id == first_id
                        && params.system_prompt.as_deref() == Some("Only in this chat.")
            )),
            "the edit must be saved on the chat it was made in"
        );
        assert_eq!(view.read(cx).state().active_model_id, "removed-local-model");
        assert_ne!(
            view.read(cx).state().model_params.system_prompt.as_deref(),
            Some("Only in this chat.")
        );

        // The chat's endpoint is gone: refuse to send and keep the draft.
        commands.lock().unwrap().clear();
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.focus(window, cx);
            s.set_value("Private question", window, cx);
        });
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert!(
            !commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::SendMessage { .. })),
            "a message must not be rerouted to another provider"
        );
        assert_eq!(composer.read(cx).value().as_ref(), "Private question");

        // Picking a preset with its own model binds this chat and unblocks it.
        window.press(&mod_shortcut("2"), cx);
        window.render_frame(cx);
        let preset = view.read(cx).state().active_preset_id;
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::SetConversationSelection { conversation_id, preset_id, .. }
                if *conversation_id == other_id && *preset_id == preset
        )));
    })
    .unwrap();
    assert_ne!(default_model, "removed-local-model");
    assert_ne!(default_prompt.as_deref(), Some("Only in this chat."));
}

/// Issue #464: "New Chat" starts from the workspace default, not from the chat being left.
#[gpui_kit::test]
fn new_chat_starts_from_the_default_model_not_the_open_chat(cx: &mut TestAppContext) {
    let mut tree = ConversationTree::new(Conversation::new("Cloud chat"));
    tree.conversation_mut().model_binding = Some(shale_core::ModelBinding {
        provider_id: None,
        provider: ProviderKind::OpenAi,
        model_id: "old-cloud-model".into(),
        endpoint: None,
        scanned_url: None,
        chosen_by_user: true,
    });
    let mut state = demo_showcase_state();
    state.select_model(ProviderKind::Ollama, "local-default");
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(tree),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_model_id, "old-cloud-model");

        window.press(&mod_shortcut("n"), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_model_id, "local-default");
        assert_eq!(view.read(cx).state().active_provider, ProviderKind::Ollama);
    })
    .unwrap();
}

fn state_with_template(command: &str, body: &str) -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state
        .prompt_library
        .upsert(shale_core::PromptTemplate::new(command, "Custom", body))
        .unwrap();
    state
}

/// Types `line` into the composer and presses Enter.
///
/// Every step is its own update, because the composer's change and Enter events are delivered
/// only when an update ends.
fn enter_line(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    view: &Entity<ShaleRootView>,
    line: &str,
) {
    type_line(cx, handle, view, line);
    press_key(cx, handle, "enter");
}

fn type_line(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    view: &Entity<ShaleRootView>,
    line: &str,
) {
    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.focus(window, cx);
            // Unlike `set_value`, this reports the change, so the picker opens as when typing.
            s.replace_all(line.to_owned(), window, cx);
        });
    })
    .unwrap();
}

fn press_key(cx: &mut TestAppContext, handle: WindowHandle<Root>, key: &str) {
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(key, cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| window.render_frame(cx))
        .unwrap();
}

fn sent_messages(commands: &Arc<Mutex<Vec<AppCommand>>>) -> Vec<String> {
    commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            AppCommand::SendMessage { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect()
}

#[gpui_kit::test]
fn issue_585_code_pasted_into_a_template_field_keeps_its_lines(cx: &mut TestAppContext) {
    let (handle, view, _commands) = mount_window(cx, demo_showcase_state());
    enter_line(cx, handle, &view, "/explain");
    cx.update_window(handle.into(), |_, window, cx| {
        let fields = view.read(cx).active_prompt_var_inputs();
        assert_eq!(fields.len(), 3, "language, audience and code");
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("a\n    b\n\tc".into()));
        fields[2].update(cx, |s, cx| s.focus(window, cx));
        window.render_frame(cx);
        window.press(&mod_shortcut("v"), cx);
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        let prompt = view.read(cx).composer_input().read(cx).value().to_string();
        assert!(prompt.contains("a\n    b\n\tc"), "{prompt}");
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_588_command_with_text_sends_the_filled_template(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());
    enter_line(cx, handle, &view, "/summarize hello {{format}} world");
    // Lines that name no template are sent as typed, even when the picker is open for them.
    for line in ["/usr/bin", "/unknown word", "/tldr"] {
        enter_line(cx, handle, &view, line);
    }

    let sent = sent_messages(&commands);
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert!(sent[0].starts_with("Summarize the content below as concise bullet points"));
    assert!(sent[0].ends_with("hello {{format}} world"), "{}", sent[0]);
    assert_eq!(sent[1..], ["/usr/bin", "/unknown word", "/tldr"]);
    assert!(commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::RecordPromptTemplateUse { command } if command == "/summarize"
    )));
}

#[gpui_kit::test]
fn issue_588_command_with_text_opens_the_strip_when_fields_are_missing(cx: &mut TestAppContext) {
    let (handle, view, commands) =
        mount_window(cx, state_with_template("/status", "Status on {{date}}."));
    enter_line(cx, handle, &view, "/fix it panics");
    cx.update_window(handle.into(), |_, window, cx| {
        let fields = view.read(cx).active_prompt_var_inputs();
        assert_eq!(fields.len(), 3, "error, language and code");
        assert_eq!(fields[0].read(cx).value().as_ref(), "it panics");
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(view.read(cx).active_prompt_var_inputs().is_empty());
        let composer = view.read(cx).composer_input().clone();
        assert_eq!(composer.read(cx).value().as_ref(), "/fix it panics");
    })
    .unwrap();

    // A template without fields has no place for the text, so nothing is sent or lost.
    enter_line(cx, handle, &view, "/status all good");
    cx.update_window(handle.into(), |_, _, cx| {
        let composer = view.read(cx).composer_input().clone();
        assert_eq!(composer.read(cx).value().as_ref(), "/status all good");
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| n.title == "Message not sent")
        );
    })
    .unwrap();
    assert!(sent_messages(&commands).is_empty());
}

#[gpui_kit::test]
fn issue_589_builtins_without_a_value_are_asked_for(cx: &mut TestAppContext) {
    let (handle, view, _commands) = mount_window(
        cx,
        state_with_template("/tr", "Translate: {{selection}} / {{clipboard}}"),
    );
    enter_line(cx, handle, &view, "/tr");
    cx.update_window(handle.into(), |_, window, cx| {
        let fields = view.read(cx).active_prompt_var_inputs();
        assert_eq!(fields.len(), 2, "selection and the empty clipboard");

        // Text copied while the strip is open must not end up in the clipboard field.
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("later copy".into()));
        fields[0].update(cx, |s, cx| s.set_value("see {{date}}", window, cx));
        window.click("prompt-var-insert-btn", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).composer_input().read(cx).value().as_ref(),
            "Translate: see {{date}} / {{clipboard}}"
        );
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| n.message.contains("{{clipboard}}") && !n.message.contains("{{date}}")),
            "the user must be told which field is still empty"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_589_clipboard_text_is_never_read_as_a_template_or_command(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_template("/paste", "{{clipboard}}"));
    let copied = "/summarize {{date}} {{model}}";
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copied.into()));
    })
    .unwrap();
    enter_line(cx, handle, &view, "/paste");
    cx.update_window(handle.into(), |_, _, cx| {
        assert_eq!(
            view.read(cx).composer_input().read(cx).value().as_ref(),
            copied
        );
    })
    .unwrap();
    press_key(cx, handle, "enter");
    assert_eq!(sent_messages(&commands), [copied]);
}

#[gpui_kit::test]
fn issue_590_prompt_editor_has_no_scope_switch_and_keeps_the_stored_flag(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let mut haiku = shale_core::PromptTemplate::new("/haiku", "Haiku", "Write a haiku.");
    haiku.is_global = false;
    state.prompt_library = shale_core::PromptLibrary::from_templates(vec![haiku]);
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Prompts;
    let (handle, _view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("settings-prompt-global-switch").is_none());
        scroll_settings_until_visible(window, "settings-edit-prompt-0", cx);
        window.click("settings-edit-prompt-0", cx);
        window.render_frame(cx);
        scroll_settings_until_visible(window, "settings-save-prompt-btn", cx);
        window.click("settings-save-prompt-btn", cx);
        window.render_frame(cx);
    })
    .unwrap();
    assert!(commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::SavePromptTemplate { template } if !template.is_global
    )));
}

#[gpui_kit::test]
fn issue_588_escape_keeps_a_line_that_starts_with_a_template_command_as_text(
    cx: &mut TestAppContext,
) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());
    let lines = ["/test", "/test folder is empty, why?"];
    for line in lines {
        type_line(cx, handle, &view, line);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // The menu or the line above the composer names both choices.
            let menu_open = view.read(cx).state().slash_menu_open;
            assert_eq!(menu_open, line == "/test");
            assert_eq!(window.try_find("slash-menu-choices").is_some(), menu_open);
            assert_eq!(
                window.try_find("composer-template-hint").is_some(),
                !menu_open
            );
        })
        .unwrap();
        press_key(cx, handle, "escape");
        cx.update_window(handle.into(), |_, window, _| {
            assert!(window.try_find("composer-template-hint").is_none());
        })
        .unwrap();
        press_key(cx, handle, "enter");
    }
    assert_eq!(sent_messages(&commands), lines);
}

#[gpui_kit::test]
fn issue_588_hint_names_the_field_and_the_defaults(cx: &mut TestAppContext) {
    let mut state = state_with_template("/ask", "{{question}} {{clipboard}}");
    let status = shale_core::PromptTemplate::new("/status", "Status", "Status on {{date}}.");
    state.prompt_library.upsert(status).unwrap();
    let (handle, view, _commands) = mount_window(cx, state);
    for (line, expected) in [
        (
            "/explain fn main() {}",
            "Enter sends /explain (code: your text, language: Rust, audience: senior engineer). \
             Esc keeps your line as text.",
        ),
        (
            "/ask why",
            "Enter opens /ask (question: your text). Esc keeps your line as text.",
        ),
        (
            "/status now",
            "/status has no field for your text. Esc keeps your line as text.",
        ),
    ] {
        type_line(cx, handle, &view, line);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let hint = window.find("composer-template-hint");
            assert_eq!(hint.label().unwrap(), expected);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn issue_588_clipboard_text_is_shown_before_anything_is_sent(cx: &mut TestAppContext) {
    let body = "{{question}}\nContext: {{clipboard}}";
    let (handle, view, commands) = mount_window(cx, state_with_template("/ask", body));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("hunter2".into()));
    })
    .unwrap();
    enter_line(cx, handle, &view, "/ask why does this fail");
    assert!(sent_messages(&commands).is_empty());
    cx.update_window(handle.into(), |_, window, cx| {
        let fields = view.read(cx).active_prompt_var_inputs();
        assert_eq!(fields.len(), 2, "question and clipboard");
        assert_eq!(fields[0].read(cx).value().as_ref(), "why does this fail");
        assert_eq!(fields[1].read(cx).value().as_ref(), "hunter2");
        fields[1].update(cx, |s, cx| s.set_value("", window, cx));
        window.click("prompt-var-insert-btn", cx);
        // Text removed from the field must not come back from the clipboard.
        assert_eq!(
            view.read(cx).composer_input().read(cx).value().as_ref(),
            "why does this fail\nContext: {{clipboard}}"
        );
    })
    .unwrap();
    assert!(sent_messages(&commands).is_empty());
}

#[gpui_kit::test]
fn issue_585_template_fields_survive_a_change_of_chat(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());
    enter_line(cx, handle, &view, "/fix it panics");
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let tree = view.read(cx).state().active_tree.clone().unwrap();
        window.click("sidebar-new-chat", cx);
        window.render_frame(cx);
        // The fields belong to the draft of their chat and come back with it.
        assert!(window.try_find("shale-prompt-var-bar").is_none());
        view.update(cx, |v, cx| {
            v.state_mut().pending_conversation_id = Some(tree.conversation().id);
            let tree = Box::new(tree);
            v.apply_core_event(
                shale_core::CoreEvent::ConversationLoaded { tree },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("shale-prompt-var-bar").is_some());
    })
    .unwrap();

    // Another template must not replace the filled fields.
    enter_line(cx, handle, &view, "/review");
    // An ordinary draft is kept below the prompt when the fields are inserted.
    enter_line(cx, handle, &view, "unrelated");
    type_line(cx, handle, &view, "also this");
    cx.update_window(handle.into(), |_, window, cx| {
        let fields = view.read(cx).active_prompt_var_inputs();
        assert_eq!(fields[0].read(cx).value().as_ref(), "it panics");
        window.render_frame(cx);
        window.click("prompt-var-insert-btn", cx);
        let prompt = view.read(cx).composer_input().read(cx).value().to_string();
        assert!(prompt.contains("it panics"), "{prompt}");
        assert!(prompt.ends_with("\n\nalso this"), "{prompt}");
    })
    .unwrap();
    let used = commands.lock().unwrap();
    assert!(!used.iter().any(|c| matches!(
        c,
        AppCommand::RecordPromptTemplateUse { command } if command == "/review"
    )));
}

#[gpui_kit::test]
fn issue_585_many_long_template_fields_stay_inside_a_small_window(cx: &mut TestAppContext) {
    let mut state = state_with_template("/form", "{{a}} {{b}} {{c}} {{d}} {{e}} {{f}}");
    state.sidebar_collapsed = false;
    let (handle, view, _commands) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
    enter_line(cx, handle, &view, "/form");
    cx.update_window(handle.into(), |_, window, cx| {
        for field in view.read(cx).active_prompt_var_inputs() {
            field.update(cx, |s, cx| s.set_value("x\n".repeat(8), window, cx));
        }
        window.render_frame(cx);
        window.render_frame(cx);
        let fields = window.find("prompt-var-fields").bounds();
        assert!(fields.size.height <= px(181.), "{fields:?}");
        assert!(window.find("shale-prompt-var-bar").bounds().top() >= px(0.));
        assert!(window.find("composer-toolbar").bounds().bottom() <= px(600.));

        // Shift+Tab goes to the last field, which has to scroll into view.
        window.press("shift-tab", cx);
        window.render_frame(cx);
        window.render_frame(cx);
        let last = window.find("prompt-var-input-5").bounds();
        assert!(
            last.bottom() <= fields.bottom() + px(1.),
            "{last:?} {fields:?}"
        );
    })
    .unwrap();
}

const SEND_MODES: [shale_core::SendMode; 2] = [
    shale_core::SendMode::EnterSends,
    shale_core::SendMode::ModEnterSends,
];

/// The key that sends the composer in `mode`.
fn send_key(mode: shale_core::SendMode) -> String {
    match mode {
        shale_core::SendMode::EnterSends => "enter".to_owned(),
        shale_core::SendMode::ModEnterSends => mod_shortcut("enter"),
    }
}

/// Dispatches one bare press or release of `key`. A press without a release before it is what a
/// held key repeats.
fn send_key_event(cx: &mut TestAppContext, handle: WindowHandle<Root>, key: &str, down: bool) {
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let keystroke = gpui_kit::Keystroke::parse_with_os(key, cx.platform_info().os).unwrap();
        let event = if down {
            gpui_kit::PlatformInput::KeyDown(gpui_kit::KeyDownEvent {
                keystroke,
                is_held: false,
                prefer_character_input: false,
            })
        } else {
            gpui_kit::PlatformInput::KeyUp(gpui_kit::KeyUpEvent { keystroke })
        };
        window.dispatch_event(event, cx);
    })
    .unwrap();
    cx.run_until_parked();
}

/// Presses `key` and keeps it down for a few repeats, without releasing it.
fn hold_key(cx: &mut TestAppContext, handle: WindowHandle<Root>, key: &str) {
    for _ in 0..4 {
        send_key_event(cx, handle, key, true);
    }
}

fn copy_text(cx: &mut TestAppContext, text: &str) {
    cx.update(|cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.into())));
}

fn composer_text(cx: &mut TestAppContext, view: &Entity<ShaleRootView>) -> String {
    view.read_with(cx, |view, cx| {
        view.composer_input().read(cx).value().to_string()
    })
}

#[gpui_kit::test]
fn issue_588_one_mod_enter_does_not_send_the_clipboard_it_just_inserted(cx: &mut TestAppContext) {
    for mode in SEND_MODES {
        let mut state = state_with_template("/tidy", "Fix the grammar: {{clipboard}}");
        state.send_mode = mode;
        let (handle, view, commands) = mount_window(cx, state);
        copy_text(cx, "hunter2");
        type_line(cx, handle, &view, "/tidy");
        press_key(cx, handle, &mod_shortcut("enter"));
        cx.run_until_parked();
        assert_eq!(composer_text(cx, &view), "Fix the grammar: hunter2");
        assert!(sent_messages(&commands).is_empty(), "{mode:?}");

        // Now that the prompt is on screen, a new press sends it once.
        press_key(cx, handle, &mod_shortcut("enter"));
        cx.run_until_parked();
        assert_eq!(sent_messages(&commands), ["Fix the grammar: hunter2"]);
    }
}

#[gpui_kit::test]
fn issue_588_attachments_are_not_sent_alone_while_fields_are_open(cx: &mut TestAppContext) {
    for mode in SEND_MODES {
        let mut state = demo_showcase_state();
        state.send_mode = mode;
        assert!(!state.composer_attachments.is_empty());
        // The send button replaces the stop button once no reply is streaming.
        if let Some(tree) = state.active_tree.as_mut()
            && let Some(leaf) = tree.conversation().active_leaf
            && let Some(message) = tree.get_mut(leaf)
        {
            message.status = MessageStatus::Complete;
        }
        let (handle, view, commands) = mount_window(cx, state);
        type_line(cx, handle, &view, "/fix");
        // The first press opens the fields. The second one is pressed inside a field.
        for _ in 0..2 {
            press_key(cx, handle, &mod_shortcut("enter"));
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                assert!(!view.active_prompt_var_inputs().is_empty(), "{mode:?}");
                assert!(!view.state().composer_attachments.is_empty(), "{mode:?}");
            });
            assert!(sent_messages(&commands).is_empty(), "{mode:?}");
        }
        cx.update_window(handle.into(), |_, window, cx| {
            window.click("composer-send-btn", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(sent_messages(&commands).is_empty(), "{mode:?}");
    }
}

#[gpui_kit::test]
fn issue_588_a_held_send_key_stops_at_the_fields_and_at_the_prompt(cx: &mut TestAppContext) {
    for mode in SEND_MODES {
        let mut state = state_with_template("/ask", "{{question}}\nContext: {{clipboard}}");
        state.send_mode = mode;
        let (handle, view, commands) = mount_window(cx, state);
        copy_text(cx, "hunter2");
        type_line(cx, handle, &view, "/ask why does this fail");
        let key = send_key(mode);

        hold_key(cx, handle, &key);
        // On Wayland and Windows the key goes on repeating after the modifier is released.
        send_key_event(cx, handle, "enter", true);
        view.read_with(cx, |view, cx| {
            let fields = view.active_prompt_var_inputs();
            assert_eq!(fields.len(), 2, "{mode:?}");
            assert_eq!(fields[0].read(cx).value().as_ref(), "why does this fail");
            assert_eq!(fields[1].read(cx).value().as_ref(), "hunter2");
        });
        assert!(sent_messages(&commands).is_empty(), "{mode:?}");
        send_key_event(cx, handle, "enter", false);

        // Enter inserts the prompt, and holding it neither sends it nor adds lines to it.
        hold_key(cx, handle, "enter");
        let prompt = "why does this fail\nContext: hunter2";
        assert_eq!(composer_text(cx, &view), prompt, "{mode:?}");
        assert!(sent_messages(&commands).is_empty(), "{mode:?}");
        send_key_event(cx, handle, "enter", false);

        hold_key(cx, handle, &key);
        assert_eq!(sent_messages(&commands), [prompt], "{mode:?}");
        send_key_event(cx, handle, &key, false);
    }
}

#[gpui_kit::test]
fn issue_588_a_held_enter_in_the_picker_only_inserts_the_prompt(cx: &mut TestAppContext) {
    for mode in SEND_MODES {
        let mut state = state_with_template("/tidy", "Fix the grammar: {{clipboard}}");
        state.send_mode = mode;
        let (handle, view, commands) = mount_window(cx, state);
        copy_text(cx, "hunter2");
        type_line(cx, handle, &view, "/tidy");
        hold_key(cx, handle, "enter");
        assert_eq!(composer_text(cx, &view), "Fix the grammar: hunter2");
        assert!(sent_messages(&commands).is_empty(), "{mode:?}");
        send_key_event(cx, handle, "enter", false);
    }
}

#[gpui_kit::test]
fn a_held_enter_still_adds_lines_when_it_does_not_send(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.send_mode = shale_core::SendMode::ModEnterSends;
    let (handle, view, _commands) = mount_window(cx, state);
    type_line(cx, handle, &view, "one");
    hold_key(cx, handle, "enter");
    assert_eq!(composer_text(cx, &view).matches('\n').count(), 4);
}

#[gpui_kit::test]
fn issue_588_a_clipboard_template_opens_as_the_hint_says_without_copied_text(
    cx: &mut TestAppContext,
) {
    let mut state = state_with_template("/ask", "{{question}} {{clipboard|none}}");
    for (command, body) in [
        ("/about", "{{question}} {{selection|nothing}}"),
        ("/tidy", "Fix the grammar: {{clipboard}}"),
    ] {
        let template = shale_core::PromptTemplate::new(command, "Custom", body);
        state.prompt_library.upsert(template).unwrap();
    }
    let (handle, view, commands) = mount_window(cx, state);
    for (line, expected) in [
        (
            "/about why",
            "Enter sends /about (question: your text, selection: nothing). \
             Esc keeps your line as text.",
        ),
        (
            "/tidy me go",
            "Enter opens /tidy (clipboard: your text). Esc keeps your line as text.",
        ),
        (
            "/ask why",
            "Enter opens /ask (question: your text). Esc keeps your line as text.",
        ),
    ] {
        type_line(cx, handle, &view, line);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let hint = window.find("composer-template-hint");
            assert_eq!(hint.label().unwrap(), expected);
        })
        .unwrap();
    }
    press_key(cx, handle, "enter");
    assert!(sent_messages(&commands).is_empty());
    view.read_with(cx, |view, cx| {
        let fields = view.active_prompt_var_inputs();
        assert_eq!(fields.len(), 2, "question and clipboard");
        assert_eq!(fields[0].read(cx).value().as_ref(), "why");
        assert_eq!(fields[1].read(cx).value().as_ref(), "none");
    });
}

#[gpui_kit::test]
fn issue_588_escape_puts_the_typed_line_above_newer_text(cx: &mut TestAppContext) {
    let (handle, view, _commands) = mount_window(cx, demo_showcase_state());
    enter_line(cx, handle, &view, "/fix it panics");
    type_line(cx, handle, &view, "also this");
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("prompt-var-cancel-btn", cx);
    })
    .unwrap();
    assert_eq!(composer_text(cx, &view), "/fix it panics\n\nalso this");
}

#[gpui_kit::test]
fn a_held_enter_on_a_built_in_command_runs_it_once_and_sends_nothing(cx: &mut TestAppContext) {
    // The composer holds a picture, which could be sent without any text.
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());
    assert!(view.read_with(cx, |view, _| !view.state().composer_attachments.is_empty()));
    type_line(cx, handle, &view, "/theme");
    hold_key(cx, handle, "enter");
    assert_eq!(composer_text(cx, &view), "");
    assert!(sent_messages(&commands).is_empty());
    send_key_event(cx, handle, "enter", false);

    // The command replaces the text of an edit, and the draft from before comes back.
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());
    type_line(cx, handle, &view, "unfinished draft");
    press_key(cx, handle, &mod_shortcut("e"));
    type_line(cx, handle, &view, "/clear");
    hold_key(cx, handle, "enter");
    assert!(sent_messages(&commands).is_empty());
    let created = commands
        .lock()
        .unwrap()
        .iter()
        .filter(|command| matches!(command, AppCommand::CreateConversation { .. }))
        .count();
    assert_eq!(created, 1);
    send_key_event(cx, handle, "enter", false);
}

#[gpui_kit::test]
fn a_held_send_key_does_not_send_the_draft_that_returns_after_an_edit(cx: &mut TestAppContext) {
    for mode in SEND_MODES {
        let mut state = demo_showcase_state();
        state.send_mode = mode;
        let (handle, view, commands) = mount_window(cx, state);
        type_line(cx, handle, &view, "unfinished draft");
        press_key(cx, handle, &mod_shortcut("e"));
        assert!(view.read_with(cx, |view, _| view.state().editing_message_id.is_some()));
        type_line(cx, handle, &view, "edited");
        hold_key(cx, handle, &send_key(mode));
        assert_eq!(composer_text(cx, &view), "unfinished draft", "{mode:?}");
        assert!(sent_messages(&commands).is_empty(), "{mode:?}");
        send_key_event(cx, handle, "enter", false);
    }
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
    // An open chat has its own prompt, which is not a preference.
    state.active_tree = None;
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

    let mut state = inspector_state();
    state.inspector_system_prompt_open = true;
    let (handle, view, commands) = mount_window(cx, state);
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
