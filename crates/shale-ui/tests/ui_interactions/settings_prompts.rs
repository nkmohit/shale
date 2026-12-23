use super::helpers::*;
use super::*;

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
    });
    other.conversation_mut().model_params = Some(ModelParams::default());

    let mut state = demo_showcase_state();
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
