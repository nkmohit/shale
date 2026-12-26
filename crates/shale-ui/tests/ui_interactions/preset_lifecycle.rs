//! Editing, deleting, and restoring presets and prompts (#586, #587, #591, #592).

use super::helpers::*;
use super::*;

use shale_core::{AssistantPreset, McpServerStatus, PresetId};
use shale_ui::ShaleUiState;

fn french_preset() -> AssistantPreset {
    let mut preset = shale_core::builtin_presets().remove(0);
    preset.id = PresetId::new();
    preset.name = "Translator".into();
    preset.system_prompt = "Answer in French".into();
    preset.default_params.temperature = Some(0.4);
    preset.hotkey_slot = None;
    preset
}

/// Settings → Presets with the French preset stored first and active.
fn presets_page_state(preset: &AssistantPreset) -> ShaleUiState {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;
    state.presets.insert(0, preset.clone());
    state.apply_preset(preset);
    state
}

fn live_prompt(state: &ShaleUiState) -> Option<&str> {
    state.model_params.system_prompt.as_deref()
}

#[gpui_kit::test]
fn saving_the_active_preset_applies_the_new_prompt_and_parameters(cx: &mut TestAppContext) {
    let preset = french_preset();
    let (handle, view, commands) = mount_window(cx, presets_page_state(&preset));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-edit-preset-0", cx);
        let prompt = view.read(cx).new_preset_prompt_input().clone();
        let temperature = view.read(cx).new_preset_temp_input().clone();
        prompt.update(cx, |s, cx| s.set_value("Answer in German", window, cx));
        temperature.update(cx, |s, cx| s.set_value("0.9", window, cx));
        window.render_frame(cx);
        window.click("settings-save-preset-btn", cx);
        window.render_frame(cx);

        let state = view.read(cx).state();
        assert_eq!(live_prompt(state), Some("Answer in German"));
        assert_eq!(state.model_params.temperature, Some(0.9));
        assert!(!state.system_prompt_scope_label().1);
    })
    .unwrap();

    assert!(
        commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::SavePreferences { preferences, .. }
                if preferences.model_params.system_prompt.as_deref() == Some("Answer in German")
        )),
        "the new prompt must survive a restart"
    );
}

/// New chats start with the edited preset, also if the open chat has another one.
#[gpui_kit::test]
fn an_edit_of_the_default_preset_is_saved_while_another_chat_is_open(cx: &mut TestAppContext) {
    let preset = french_preset();
    let mut state = presets_page_state(&preset);
    state.active_tree = None;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let mut chat = Conversation::new("Other preset");
        chat.preset_id = view.read(cx).state().presets.last().map(|p| p.id);
        chat.model_binding = Some(shale_core::ModelBinding {
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            endpoint: None,
            scanned_url: None,
            chosen_by_user: true,
        });
        chat.model_params = Some(ModelParams::default());
        view.update(cx, |v, cx| {
            let tree = Box::new(ConversationTree::new(chat.clone()));
            v.state_mut().accept_initial_conversation = true;
            v.apply_core_event(CoreEvent::ConversationLoaded { tree }, window, cx);
            v.state_mut().mode = AppMode::Settings;
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_preset_id, chat.preset_id);
        commands.lock().unwrap().clear();
        window.click("settings-edit-preset-0", cx);
        let prompt = view.read(cx).new_preset_prompt_input().clone();
        prompt.update(cx, |s, cx| s.set_value("Answer in German", window, cx));
        window.render_frame(cx);
        window.click("settings-save-preset-btn", cx);
    })
    .unwrap();

    assert!(commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::SavePreferences { preferences, .. }
            if preferences.model_params.system_prompt.as_deref() == Some("Answer in German")
    )));
}

#[gpui_kit::test]
fn deleting_the_active_preset_stops_using_its_prompt(cx: &mut TestAppContext) {
    let preset = french_preset();
    let (handle, view, commands) = mount_window(cx, presets_page_state(&preset));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-delete-preset-0", cx);
        window.render_frame(cx);
        window.click("delete-confirm-accept", cx);
        window.render_frame(cx);
        let state = view.read(cx).state();
        assert_eq!(state.active_preset_id, None);
        assert_eq!(state.model_params, ModelParams::default());
    })
    .unwrap();

    assert!(
        commands.lock().unwrap().iter().any(
            |c| matches!(c, AppCommand::DeletePreset { preset_id } if *preset_id == preset.id)
        )
    );
}

/// The limit on MCP servers must not end without a word, in any window.
#[test]
fn deleting_the_active_preset_says_that_its_server_limit_ended() {
    let limit_notices = |state: &ShaleUiState| {
        state
            .notifications
            .iter()
            .filter(|toast| toast.title == "MCP server limit ended")
            .map(|toast| toast.count)
            .sum::<usize>()
    };
    let unlimited = french_preset();
    let mut limited = unlimited.clone();
    limited.enabled_mcp_servers = vec!["files".into()];
    for (preset, expected) in [(&unlimited, 0), (&limited, 1)] {
        let deleted_event = || CoreEvent::PresetsUpdated {
            presets: Vec::new(),
            active_preset_id: None,
        };

        let mut this_window = presets_page_state(preset);
        this_window.remove_preset(preset.id);
        let _ = this_window.apply_core_event(deleted_event());
        assert_eq!(limit_notices(&this_window), expected);

        let mut other_window = presets_page_state(preset);
        let _ = other_window.apply_core_event(CoreEvent::PresetsUpdated {
            presets: vec![preset.clone()],
            active_preset_id: Some(preset.id),
        });
        let _ = other_window.apply_core_event(deleted_event());
        assert_eq!(limit_notices(&other_window), expected);
    }
}

#[gpui_kit::test]
fn resetting_builtins_keeps_server_limits_and_shortcuts(cx: &mut TestAppContext) {
    let mut custom = french_preset();
    custom.hotkey_slot = Some(2);
    let mut state = presets_page_state(&custom);
    let builtins = shale_core::builtin_presets();
    // The first built-in is edited, and the second was deleted before its slot was reused.
    state.presets.retain(|p| p.id != builtins[1].id);
    let edited = state
        .presets
        .iter_mut()
        .find(|p| p.id == builtins[0].id)
        .unwrap();
    edited.system_prompt = "Edited".into();
    edited.enabled_mcp_servers = vec!["files".into()];
    edited.hotkey_slot = Some(9);
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-reset-builtin-presets-btn", cx);
        window.render_frame(cx);
        let presets = &view.read(cx).state().presets;
        let find = |id: PresetId| presets.iter().find(|p| p.id == id).unwrap();
        assert_eq!(find(custom.id).hotkey_slot, Some(2));
        assert_eq!(find(builtins[1].id).hotkey_slot, None);
    })
    .unwrap();

    let commands = commands.lock().unwrap();
    let saved = commands
        .iter()
        .find_map(|c| match c {
            AppCommand::SavePreset { preset } if preset.id == builtins[0].id => Some(preset),
            _ => None,
        })
        .unwrap();
    assert_eq!(saved.system_prompt, builtins[0].system_prompt);
    assert_eq!(saved.enabled_mcp_servers, ["files"]);
    assert_eq!(saved.hotkey_slot, Some(9));
}

/// Another window learns about the change only through `PresetsUpdated`.
#[test]
fn preset_changes_from_another_window_apply_without_replacing_overrides() {
    let preset = french_preset();
    let mut state = presets_page_state(&preset);
    let publish = |state: &mut ShaleUiState, presets: Vec<AssistantPreset>, active| {
        let _ = state.apply_core_event(CoreEvent::PresetsUpdated {
            presets,
            active_preset_id: active,
        });
    };
    publish(&mut state, vec![preset.clone()], Some(preset.id));
    state.model_params.temperature = Some(1.3);

    let mut edited = preset.clone();
    edited.system_prompt = "Answer in German".into();
    edited.default_params.temperature = Some(0.9);
    publish(&mut state, vec![edited], Some(preset.id));
    assert_eq!(live_prompt(&state), Some("Answer in German"));
    assert_eq!(
        state.model_params.temperature,
        Some(1.3),
        "a value the user changed by hand stays"
    );

    publish(&mut state, Vec::new(), None);
    assert_eq!(live_prompt(&state), None);
    assert_eq!(state.model_params.temperature, Some(1.3));
}

#[gpui_kit::test]
fn saving_a_preset_on_a_taken_slot_leaves_one_preset_on_it(cx: &mut TestAppContext) {
    let preset = french_preset();
    let (handle, view, _commands) = mount_window(cx, presets_page_state(&preset));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-edit-preset-0", cx);
        window.render_frame(cx);
        window.click("settings-preset-slot-1", cx);
        window.render_frame(cx);
        window.click("settings-save-preset-btn", cx);
        window.render_frame(cx);
        let on_slot: Vec<PresetId> = view
            .read(cx)
            .state()
            .presets
            .iter()
            .filter(|p| p.hotkey_slot == Some(1))
            .map(|p| p.id)
            .collect();
        assert_eq!(on_slot, [preset.id]);
    })
    .unwrap();
}

#[test]
fn mcp_tool_count_follows_the_servers_bound_to_the_active_preset() {
    let mut state = demo_showcase_state();
    let connected: Vec<(String, usize)> = state
        .mcp_servers
        .iter()
        .filter_map(|(cfg, status)| match status {
            McpServerStatus::Connected { tool_count } if cfg.enabled => {
                Some((cfg.id.clone(), *tool_count))
            }
            _ => None,
        })
        .collect();
    let total: usize = connected.iter().map(|(_, count)| count).sum();
    let (server_id, tool_count) = connected[0].clone();

    let mut preset = french_preset();
    state.presets.push(preset.clone());
    state.apply_preset(&preset);
    assert_eq!(state.connected_mcp_tool_count(), total);
    preset.enabled_mcp_servers = vec![server_id];
    state.store_preset(preset);
    assert_eq!(state.connected_mcp_tool_count(), tool_count);
}

#[gpui_kit::test]
fn prompts_page_offers_to_restore_deleted_builtins(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Prompts;
    let custom = shale_core::PromptTemplate::new("/custom-note", "Custom Note", "Keep me.");
    state.prompt_library.upsert(custom.clone()).unwrap();
    let explain_idx = state
        .prompt_library
        .all()
        .iter()
        .position(|t| t.id == "builtin:explain")
        .unwrap();
    let delete_btn = gpui_kit::SharedString::from(format!("settings-delete-prompt-{explain_idx}"));
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        scroll_settings_until_visible(window, delete_btn.clone(), cx);
        window.click(delete_btn, cx);
        let msg = window
            .find("delete-confirm-message")
            .label()
            .expect("dialog message exposed to accessibility tree")
            .to_string();
        assert!(msg.contains("“/explain”"), "{msg}");
        window.click("delete-confirm-accept", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .prompt_library
                .get("/explain")
                .is_none()
        );
        assert!(
            view.read(cx)
                .state()
                .prompt_library
                .get("/custom-note")
                .is_some()
        );

        scroll_settings_until_visible(window, "settings-restore-builtin-prompts-btn", cx);
        window.click("settings-restore-builtin-prompts-btn", cx);
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::RestoreBuiltinPromptTemplates))
        );

        let mut restored = shale_core::builtin_prompt_templates();
        restored.push(custom.clone());
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PromptTemplatesUpdated {
                    templates: restored,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let state = view.read(cx).state();
        let explain = state.prompt_library.get("/explain").unwrap();
        assert_eq!(explain.id, "builtin:explain");
        assert!(explain.is_builtin);
        assert_eq!(
            state
                .prompt_library
                .get("/custom-note")
                .map(|t| t.body.as_str()),
            Some("Keep me.")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn preset_editor_manages_ordered_fallbacks_and_saves_them(cx: &mut TestAppContext) {
    let preset = french_preset();
    let state = presets_page_state(&preset);
    let providers: Vec<_> = state
        .providers
        .iter()
        .filter(|c| c.has_endpoint())
        .take(2)
        .cloned()
        .collect();
    assert_eq!(providers.len(), 2, "demo state should have two providers");
    let first_id = providers[0].id;
    let second_id = providers[1].id;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-edit-preset-0", cx);
        window.render_frame(cx);

        let fallback_input = view.read(cx).new_preset_fallback_model_input().clone();
        window.click(format!("settings-preset-fallback-provider-{first_id}"), cx);
        fallback_input.update(cx, |s, cx| s.set_value("backup-first", window, cx));
        window.click("settings-preset-add-fallback-btn", cx);
        window.render_frame(cx);

        window.click(format!("settings-preset-fallback-provider-{second_id}"), cx);
        fallback_input.update(cx, |s, cx| s.set_value("backup-second", window, cx));
        window.click("settings-preset-add-fallback-btn", cx);
        window.render_frame(cx);

        // Move the second entry up so order becomes [backup-second, backup-first].
        window.click("settings-preset-fallback-up-1", cx);
        window.render_frame(cx);
        window.click("settings-save-preset-btn", cx);
        window.render_frame(cx);
    })
    .unwrap();

    let expected = vec![
        (second_id, "backup-second".to_owned()),
        (first_id, "backup-first".to_owned()),
    ];
    assert!(
        commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::SavePreset { preset: saved } if saved.fallback == expected
        )),
        "SavePreset should carry the ordered fallback list"
    );
}

#[gpui_kit::test]
fn message_row_renders_via_fallback_badge(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let conv = Conversation::new("Fallback chat");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let user = tree
        .insert_new_message(Message::user(conv_id, None, "Hello"))
        .unwrap();
    let mut assistant = Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::OpenAi,
        "gpt-4o-mini",
        "Recovered cleanly.",
        MessageStatus::Complete,
    );
    assistant.fallback_from_model = Some("claude-sonnet-4-20250514".into());
    tree.insert_new_message(assistant).unwrap();
    state.active_tree = Some(tree);
    state.rebuild_active_path_cache();
    state.mode = AppMode::Chat;

    let (handle, _view, _commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let badge = window.find("msg-fallback-badge-1");
        let w: f32 = badge.bounds().size.width.into();
        let h: f32 = badge.bounds().size.height.into();
        assert!(
            w > 0.0 && h > 0.0,
            "assistant message answered via fallback must render a visible badge"
        );
    })
    .unwrap();
}
