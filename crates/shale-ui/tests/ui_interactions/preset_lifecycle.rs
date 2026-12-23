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
            AppCommand::SavePreferences { preferences }
                if preferences.model_params.system_prompt.as_deref() == Some("Answer in German")
        )),
        "the new prompt must survive a restart"
    );
}

#[gpui_kit::test]
fn deleting_the_active_preset_stops_using_its_prompt(cx: &mut TestAppContext) {
    let preset = french_preset();
    let (handle, view, commands) = mount_window(cx, presets_page_state(&preset));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-delete-preset-0", cx);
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
    let (handle, _view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-restore-builtin-prompts-btn", cx);
    })
    .unwrap();
    assert!(
        commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::RestoreBuiltinPromptTemplates))
    );
}
