//! Tests of preferences, presets and shortcuts.

use shale_core::{
    ActivePreset, AppCommand, AppPreferences, AssistantPreset, Conversation, ConversationId,
    ConversationTree, CoreEvent, DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT, GlobalHotkeyState,
    GlobalHotkeyStatus, ModelParams, PresetId, ProviderKind, builtin_presets,
};

use shale_core::PreferenceChange;

use super::super::ShaleUiState;
use super::super::settings::validate_global_shortcut_input;

use super::window_state;

#[test]
fn select_preset_slot_supports_slots_6_through_9() {
    let mut state = ShaleUiState::loaded();
    let mut ids = Vec::new();
    for slot in 6..=9u8 {
        let id = PresetId::new();
        state.presets.push(AssistantPreset {
            id,
            name: format!("Custom Preset {slot}"),
            description: format!("Slot {slot} persona"),
            icon: "bot".into(),
            system_prompt: format!("System prompt for slot {slot}"),
            default_provider: Some(ProviderKind::OpenAi),
            default_instance: None,
            default_model: Some(format!("gpt-slot-{slot}")),
            default_params: ModelParams::default(),
            enabled_mcp_servers: Vec::new(),
            fallback: Vec::new(),
            hotkey_slot: Some(slot),
        });
        ids.push((slot, id));
    }

    for (slot, expected_id) in ids {
        let selected = state.select_preset_slot(slot);
        assert_eq!(selected, Some(expected_id));
        assert_eq!(state.active_preset_id, Some(expected_id));
        assert_eq!(state.active_model_id, format!("gpt-slot-{slot}"));
    }

    assert_eq!(state.select_preset_slot(10), None);
}

#[test]
fn global_shortcut_validator_detects_conflicts_and_reserved_keys() {
    assert_eq!(
        validate_global_shortcut_input("Alt+Space"),
        Ok("Alt+Space".to_owned())
    );
    assert_eq!(
        validate_global_shortcut_input("CmdOrCtrl+Shift+Space"),
        Ok("CmdOrCtrl+Shift+Space".to_owned())
    );
    // Ctrl+Alt is AltGr on Windows.
    if cfg!(target_os = "windows") {
        let alt_gr_err = validate_global_shortcut_input("ctrl-alt-q").unwrap_err();
        assert!(alt_gr_err.contains("AltGr"));
    } else {
        assert_eq!(
            validate_global_shortcut_input("ctrl-alt-q"),
            Ok("Ctrl+Alt+Q".to_owned())
        );
    }

    // Missing modifier rejected.
    assert!(validate_global_shortcut_input("Space").is_err());
    assert!(validate_global_shortcut_input("Shift+A").is_err());

    // OS-reserved shortcuts rejected. The table for all platforms is in shale-core.
    let reserved: &[&str] = if cfg!(target_os = "macos") {
        &["CmdOrCtrl+Space", "Ctrl+Space", "Cmd+W", "Cmd+Shift+4"]
    } else {
        &["Ctrl+Alt+Delete", "Alt+F4", "Super+L"]
    };
    for raw in reserved {
        let err = validate_global_shortcut_input(raw).unwrap_err();
        assert!(err.contains("reserved"), "{raw}: {err}");
    }
    if cfg!(target_os = "macos") {
        assert_eq!(
            validate_global_shortcut_input("Cmd+J"),
            Ok("Super+J".to_owned())
        );
        let focus_err = validate_global_shortcut_input("Cmd+L").unwrap_err();
        assert!(focus_err.contains("'Focus Composer'"), "{focus_err}");
    }

    // Built-in Shale shortcuts rejected with specific conflict label.
    let palette_err = validate_global_shortcut_input("CmdOrCtrl+K").unwrap_err();
    assert!(palette_err.contains("Command Palette"));
    let arena_err = validate_global_shortcut_input("CmdOrCtrl+Shift+A").unwrap_err();
    assert!(arena_err.contains("Multi-Model Arena"));

    for (raw, label) in [
        ("CmdOrCtrl+Shift+N", "New Window"),
        ("CmdOrCtrl+U", "Attach File"),
        ("CmdOrCtrl+1", "Select Preset 1"),
        ("CmdOrCtrl+0", "Zoom Reset"),
        ("CmdOrCtrl+Shift+R", "Regenerate Conversation Title"),
    ] {
        let err = validate_global_shortcut_input(raw).unwrap_err();
        assert!(err.contains(&format!("'{label}'")), "{raw}: {err}");
    }

    // Multi-primary shortcuts (e.g. Ctrl+Super+K) must NOT falsely conflict with single-primary shortcuts.
    assert_eq!(
        validate_global_shortcut_input("Ctrl+Super+K"),
        Ok("Ctrl+Super+K".to_owned())
    );
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        validate_global_shortcut_input("CmdOrCtrl+Super+K"),
        Ok("CmdOrCtrl+Super+K".to_owned())
    );
    #[cfg(target_os = "macos")]
    {
        // On macOS, CmdOrCtrl resolves to Super/Cmd, so CmdOrCtrl+Super+K collapses to ⌘K (Command Palette).
        let dup_cmd_err = validate_global_shortcut_input("CmdOrCtrl+Super+K").unwrap_err();
        assert!(dup_cmd_err.contains("Command Palette"));
        assert_eq!(
            validate_global_shortcut_input("CmdOrCtrl+Ctrl+K"),
            Ok("CmdOrCtrl+Ctrl+K".to_owned())
        );
    }

    // Bare function keys pass UI validation (matching backend parse_shortcut).
    assert_eq!(validate_global_shortcut_input("F8"), Ok("F8".to_owned()));
}

#[test]
fn global_hotkey_status_event_and_preferences_roundtrip() {
    let mut state = ShaleUiState::default();
    assert_eq!(
        state.global_quick_ask_shortcut,
        DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT
    );
    assert!(!state.keep_in_tray);

    state.apply_core_event(CoreEvent::GlobalHotkeyStatusUpdated {
        status: GlobalHotkeyStatus {
            state: GlobalHotkeyState::Degraded,
            backend: "Wayland XDG GlobalShortcuts Portal".into(),
            shortcut: "Ctrl+Shift+Space".into(),
            portal_trigger_description: None,
            diagnostic: Some("portal unavailable".into()),
            fallback_instructions: Some("Install xdg-desktop-portal-hyprland".into()),
        },
    });
    assert_eq!(
        state.global_hotkey_status.state,
        GlobalHotkeyState::Degraded
    );
    assert!(state.global_shortcut_conflict.is_none());

    state.global_quick_ask_shortcut = "Alt+Space".into();
    state.keep_in_tray = true;
    state.show_timestamps = false;
    let prefs = state.to_preferences();
    assert_eq!(prefs.global_quick_ask_shortcut, "Alt+Space");
    assert!(prefs.keep_in_tray);
    assert!(!prefs.show_timestamps);

    let mut restored = ShaleUiState::default();
    restored.apply_core_event(CoreEvent::PreferencesLoaded { preferences: prefs });
    assert_eq!(restored.global_quick_ask_shortcut, "Alt+Space");
    assert!(restored.keep_in_tray);
    assert!(!restored.show_timestamps);
}

#[test]
fn unconfirmed_preference_change_survives_loads_until_its_value_comes_back() {
    let prompt = |text: &str| PreferenceChange::SystemPrompt(Some(text.into()));
    let loaded = |text: &str, compact_density: bool| {
        let mut preferences = AppPreferences {
            compact_density,
            ..AppPreferences::default()
        };
        prompt(text).apply_to(&mut preferences);
        CoreEvent::PreferencesLoaded { preferences }
    };
    let shown = |state: &ShaleUiState| state.model_params.system_prompt.clone().unwrap();

    let mut state = ShaleUiState::default();
    state.change_preference(prompt("Fre"));
    assert_eq!(state.take_unsent_preference_changes(), [prompt("Fre")]);
    assert!(state.take_unsent_preference_changes().is_empty());
    state.change_preference(prompt("French"));

    // Another window changes something else, then the first save comes back late.
    state.apply_core_event(loaded("old", true));
    assert_eq!(shown(&state), "French");
    assert!(state.compact_density);
    state.apply_core_event(loaded("Fre", true));
    assert_eq!(shown(&state), "French");

    // Once this window's own save is back, a newer prompt from another window applies.
    assert_eq!(state.take_unsent_preference_changes(), [prompt("French")]);
    state.apply_core_event(loaded("French", true));
    state.apply_core_event(loaded("German", true));
    assert_eq!(shown(&state), "German");
}

#[test]
fn change_that_could_not_be_saved_gives_way_to_a_newer_stored_value() {
    let prompt = |text: &str| PreferenceChange::SystemPrompt(Some(text.into()));
    let loaded = |text: &str, compact_density: bool| {
        let mut preferences = AppPreferences {
            compact_density,
            ..AppPreferences::default()
        };
        prompt(text).apply_to(&mut preferences);
        CoreEvent::PreferencesLoaded { preferences }
    };
    let saved_prompt = |state: &ShaleUiState| state.to_preferences().model_params.system_prompt;

    let mut state = ShaleUiState::default();
    state.apply_core_event(loaded("old", false));
    state.change_preference(prompt("French"));
    assert_eq!(state.take_unsent_preference_changes(), [prompt("French")]);
    state.apply_core_event(CoreEvent::PreferenceChangeFailed {
        change: prompt("French"),
    });

    // Another window changes something else: the stored prompt is still the old one.
    state.apply_core_event(loaded("old", true));
    assert_eq!(saved_prompt(&state).as_deref(), Some("French"));

    // Another window saves a newer prompt, which this window's next save must not undo.
    state.apply_core_event(loaded("German", true));
    assert_eq!(saved_prompt(&state).as_deref(), Some("German"));

    // Without a newer value, the refused change is sent again with the next one.
    let failed = CoreEvent::PreferenceChangeFailed {
        change: prompt("Greek"),
    };
    state.change_preference(prompt("Greek"));
    state.take_unsent_preference_changes();
    state.apply_core_event(failed);
    assert_eq!(state.take_unsent_preference_changes(), [prompt("Greek")]);

    // A late failure does not touch an edit made since.
    state.change_preference(prompt("Dutch"));
    assert_eq!(state.take_unsent_preference_changes(), [prompt("Dutch")]);
    state.apply_core_event(CoreEvent::PreferenceChangeFailed {
        change: prompt("French"),
    });
    assert!(state.take_unsent_preference_changes().is_empty());
}

#[test]
fn applying_a_preset_drops_an_unsaved_prompt_edit() {
    let mut state = ShaleUiState::loaded();
    state.change_preference(PreferenceChange::SystemPrompt(Some("Draft".into())));
    let preset = state.presets[0].clone();
    state.apply_preset(&preset);
    assert!(state.take_unsent_preference_changes().is_empty());
}

#[test]
fn window_keeps_its_model_parameters_and_preset() {
    let loaded = |model: &str, prompt: &str| {
        let mut preferences = AppPreferences {
            active_model_id: model.into(),
            active_provider: ProviderKind::OpenAi,
            ..AppPreferences::default()
        };
        preferences.model_params.system_prompt = Some(prompt.into());
        CoreEvent::PreferencesLoaded { preferences }
    };
    let presets = builtin_presets();
    let presets_loaded = |presets: &[AssistantPreset], active: usize| CoreEvent::PresetsUpdated {
        presets: presets.to_vec(),
        active_preset_id: Some(presets[active].id),
    };

    // A new window starts with the shared default.
    let mut a = window_state();
    let effect = a.apply_core_event(loaded("default-model", "Default"));
    assert!(effect.sync_model_params);
    a.apply_core_event(presets_loaded(&presets, 1));
    assert_eq!(a.active_model_id, "default-model");
    assert_eq!(a.active_preset_id, Some(presets[1].id));

    // Its own choice becomes the default for the next new window.
    a.select_model(ProviderKind::OpenAi, "window-a");
    assert_eq!(a.preferences_to_save().active_model_id, "window-a");

    // Another window chooses something else, or a third one opens and reloads everything.
    let effect = a.apply_core_event(loaded("window-b", "From B"));
    assert!(!effect.sync_model_params);
    a.apply_core_event(presets_loaded(&presets, 2));
    assert_eq!(a.active_model_id, "window-a");
    assert_eq!(a.model_params.system_prompt.as_deref(), Some("Default"));
    assert_eq!(a.active_preset_id, Some(presets[1].id));

    // Saving an unrelated setting here must not undo the choice made there.
    a.compact_density = true;
    let saved = a.preferences_to_save();
    assert!(saved.compact_density);
    assert_eq!(saved.active_model_id, "window-b");
    assert_eq!(saved.model_params.system_prompt.as_deref(), Some("From B"));
    // Choosing the same model again is still a choice.
    a.select_model(ProviderKind::OpenAi, "window-a");
    assert_eq!(a.preferences_to_save().active_model_id, "window-a");
    // Also before the save has come back.
    assert_eq!(a.preferences_to_save().active_model_id, "window-a");

    // A preset deleted elsewhere is gone here too.
    a.apply_core_event(presets_loaded(&presets[2..], 0));
    assert_eq!(a.active_preset_id, None);
}

#[test]
fn commands_name_the_preset_only_once_the_stored_ones_are_known() {
    let mut state = window_state();
    assert!(state.active_preset_id.is_some(), "a built-in one is shown");
    assert_eq!(state.active_preset_for_command(), ActivePreset::Unknown);

    let presets = builtin_presets();
    let id = presets[1].id;
    for (active, expected) in [(Some(id), ActivePreset::Id(id)), (None, ActivePreset::None)] {
        let mut state = window_state();
        state.apply_core_event(CoreEvent::PresetsUpdated {
            presets: presets.clone(),
            active_preset_id: active,
        });
        assert_eq!(state.active_preset_for_command(), expected);
    }
    state.apply_preset(&presets[2]);
    assert_eq!(state.active_preset_for_command(), ActivePreset::Unknown);
}

#[test]
fn changed_parameter_does_not_undo_the_model_chosen_in_another_window() {
    let loaded = |model: &str| CoreEvent::PreferencesLoaded {
        preferences: AppPreferences {
            active_model_id: model.into(),
            active_provider: ProviderKind::OpenAi,
            ..AppPreferences::default()
        },
    };
    let mut a = window_state();
    a.apply_core_event(loaded("default-model"));
    a.apply_core_event(loaded("window-b"));

    a.change_preference(PreferenceChange::Temperature(Some(0.3)));
    a.compact_density = true;
    let saved = a.preferences_to_save();
    assert_eq!(saved.active_model_id, "window-b");
    assert_eq!(saved.model_params.temperature, Some(0.3));
    assert_eq!(a.active_model_id, "default-model");
}

#[test]
fn preset_edited_elsewhere_applies_here_without_becoming_a_choice() {
    let mut presets = builtin_presets();
    let updated = |presets: &[AssistantPreset], active: usize| CoreEvent::PresetsUpdated {
        presets: presets.to_vec(),
        active_preset_id: Some(presets[active].id),
    };
    let mut a = window_state();
    a.apply_core_event(CoreEvent::PreferencesLoaded {
        preferences: AppPreferences::default(),
    });
    a.apply_core_event(updated(&presets, 0));
    let preset = presets[0].clone();
    a.apply_preset(&preset);
    let _ = a.preferences_to_save();

    // Another window selects the second preset and edits the one that is active here.
    presets[0].system_prompt = "Edited elsewhere".into();
    a.apply_core_event(updated(&presets, 1));
    assert_eq!(a.active_preset_id, Some(presets[0].id));
    assert_eq!(
        a.model_params.system_prompt.as_deref(),
        Some("Edited elsewhere")
    );
    assert_eq!(a.saved_chat_settings, Some(a.chat_settings()));
}

#[test]
fn saving_preferences_reports_only_what_changed_since_they_were_loaded() {
    let saved = |state: &mut ShaleUiState| match state.save_preferences_command() {
        AppCommand::SavePreferences { preferences, base } => (preferences, *base.unwrap()),
        other => panic!("unexpected command {other:?}"),
    };
    let mut state = ShaleUiState::default();
    state.apply_core_event(CoreEvent::PreferencesLoaded {
        preferences: AppPreferences {
            monthly_budget_usd: 50.0,
            ..Default::default()
        },
    });
    state.sidebar_collapsed = true;
    let (first, base) = saved(&mut state);
    assert!(first.sidebar_collapsed && !base.sidebar_collapsed);
    assert_eq!(
        AppPreferences {
            sidebar_collapsed: false,
            ..first.clone()
        },
        base
    );

    // Undoing a change before the engine has answered is a change as well.
    state.sidebar_collapsed = false;
    let (second, base) = saved(&mut state);
    assert!(!second.sidebar_collapsed);
    assert_eq!(base, first);
}

#[test]
fn zoom_scale_steps_in_5_percent_increments_across_85_to_140() {
    let mut state = ShaleUiState::default();
    assert!((state.ui_font_scale - 1.0).abs() < 1e-6);

    // Step up in 5% increments all the way to 140%.
    for expected_pct in [105, 110, 115, 120, 125, 130, 135, 140] {
        state.step_ui_font_scale(0.05);
        let actual_pct = (state.ui_font_scale * 100.0).round() as u32;
        assert_eq!(actual_pct, expected_pct);
    }
    // Further zoom-in clamps cleanly at 140%.
    state.step_ui_font_scale(0.05);
    assert_eq!((state.ui_font_scale * 100.0).round() as u32, 140);

    // Zooming out from persisted 1.40 steps cleanly to 135% (not 121%).
    state.step_ui_font_scale(-0.05);
    assert_eq!((state.ui_font_scale * 100.0).round() as u32, 135);

    // Step down to 85% and verify lower clamp.
    state.set_ui_font_scale(0.90);
    state.step_ui_font_scale(-0.05);
    assert_eq!((state.ui_font_scale * 100.0).round() as u32, 85);
    state.step_ui_font_scale(-0.05);
    assert_eq!((state.ui_font_scale * 100.0).round() as u32, 85);
}

#[test]
fn synced_changes_do_not_undo_a_newer_selection() {
    let shown = Conversation::new("On screen");
    let shown_id = shown.id;
    let clicked_id = ConversationId::new();
    let mut state = ShaleUiState {
        active_tree: Some(ConversationTree::new(shown)),
        ..ShaleUiState::default()
    };
    let reloaded = |state: &mut ShaleUiState, conversation_ids: &[ConversationId]| {
        let event = CoreEvent::ConversationsSynced {
            conversation_ids: conversation_ids.to_vec(),
        };
        state.apply_core_event(event).reload_conversation
    };
    assert_eq!(reloaded(&mut state, &[shown_id]), Some(shown_id));

    // Another chat was clicked and is still loading.
    state.pending_conversation_id = Some(clicked_id);
    assert_eq!(reloaded(&mut state, &[shown_id]), None);
    assert_eq!(
        reloaded(&mut state, &[shown_id, clicked_id]),
        Some(clicked_id)
    );

    // A new chat is being created.
    state.begin_create_conversation();
    assert_eq!(reloaded(&mut state, &[shown_id, clicked_id]), None);
}
