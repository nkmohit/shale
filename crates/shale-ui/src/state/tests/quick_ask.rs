//! Tests of Quick Ask.

use shale_core::{
    CoreEvent, DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT, DiscoveredRuntimeSummary, GlobalHotkeyState,
    GlobalHotkeyStatus, ModelInfo, ProviderConfig, ProviderKind,
};

use super::super::ShaleUiState;
use super::super::settings::format_global_shortcut_display;
use super::super::types::AppMode;

#[test]
fn quick_ask_defaults_to_active_model_or_first_configured_provider() {
    let mut state = ShaleUiState::loaded();
    assert_ne!(state.quick_ask.model_id, "gpt-4.1-mini");
    assert_eq!(state.quick_ask.provider, state.active_provider);
    assert_eq!(state.quick_ask.model_id, state.active_model_id);
    assert!(state.is_quick_ask_provider_missing_key());

    // Configure only an OpenAI-compatible provider while default Anthropic has no key.
    let mut compat = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    compat.display_name = "OpenRouter".into();
    let compat_id = compat.id;
    state.providers.push(compat);
    state.configured_provider_ids.push(compat_id);
    state.models_by_provider_id.insert(
        compat_id,
        vec![ModelInfo {
            id: "anthropic/claude-sonnet-4".into(),
            display_name: "Claude Sonnet 4".into(),
            provider_kind: ProviderKind::OpenAiCompatible,
            context_window: 200_000,
            max_output_tokens: 8_192,
            supports_vision: Some(true),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        }],
    );

    state.sync_quick_ask_model();
    assert_eq!(state.quick_ask.provider_id, Some(compat_id));
    assert_eq!(state.quick_ask.provider, ProviderKind::OpenAiCompatible);
    assert_eq!(state.quick_ask.model_id, "anthropic/claude-sonnet-4");
    assert_eq!(state.quick_ask_provider_label(), "OpenRouter");
    assert!(!state.is_quick_ask_provider_missing_key());

    // Configured options must appear first in the inline picker list.
    let options = state.quick_ask_model_options();
    assert!(!options.is_empty());
    assert!(options[0].is_configured);
    assert_eq!(options[0].provider_id, Some(compat_id));
}

#[test]
fn quick_ask_allows_keyless_openai_compatible_endpoint_with_base_url() {
    let mut state = ShaleUiState::loaded();
    // Default blank OpenAiCompatible (empty base_url, no key) is not ready.
    let blank_compat_id = state
        .providers
        .iter()
        .find(|c| c.kind == ProviderKind::OpenAiCompatible)
        .map(|c| c.id);
    assert!(!state.is_provider_ready(blank_compat_id, ProviderKind::OpenAiCompatible));

    // Add a keyless local/self-hosted OpenAI-compatible server (e.g., mock-server / vLLM).
    let mut local_compat = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    local_compat.display_name = "Local vLLM".into();
    local_compat.base_url = "http://127.0.0.1:18080/v1".into();
    let local_compat_id = local_compat.id;
    state.providers.push(local_compat);
    state.models_by_provider_id.insert(
        local_compat_id,
        vec![ModelInfo {
            id: "mock-model".into(),
            display_name: "Mock Model".into(),
            provider_kind: ProviderKind::OpenAiCompatible,
            context_window: 32_768,
            max_output_tokens: 4_096,
            supports_vision: Some(false),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        }],
    );

    assert!(state.is_provider_ready(Some(local_compat_id), ProviderKind::OpenAiCompatible));
    assert!(state.is_provider_ready(None, ProviderKind::OpenAiCompatible));

    state.sync_quick_ask_model();
    assert_eq!(state.quick_ask.provider_id, Some(local_compat_id));
    assert_eq!(state.quick_ask.provider, ProviderKind::OpenAiCompatible);
    assert_eq!(state.quick_ask.model_id, "mock-model");
    assert!(!state.is_quick_ask_provider_missing_key());

    let options = state.quick_ask_model_options();
    assert!(!options.is_empty());
    assert!(options[0].is_configured);
    assert_eq!(options[0].provider_id, Some(local_compat_id));
}

#[test]
fn quick_ask_syncs_after_models_updated_then_local_runtimes_discovered() {
    let mut state = ShaleUiState::loaded();
    let ollama_id = state
        .providers
        .iter()
        .find(|c| c.kind == ProviderKind::Ollama)
        .expect("default providers should include Ollama")
        .id;

    // Simulate a stale missing-key error before local discovery completes.
    state.quick_ask.error = Some(
        "Anthropic: API key is not configured. Switch models or add a key in Settings → Providers."
            .into(),
    );

    let ollama_model = ModelInfo {
        id: "llama3.2:latest".into(),
        display_name: "Llama 3.2".into(),
        provider_kind: ProviderKind::Ollama,
        context_window: 128_000,
        max_output_tokens: 4_096,
        supports_vision: Some(false),
        supports_tools: true,
        supports_reasoning: false,
        supports_image_output: false,
        pricing: None,
    };

    // Engine emits ModelsUpdated BEFORE LocalRuntimesDiscovered.
    let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
        provider_id: Some(ollama_id),
        provider: ProviderKind::Ollama,
        models: vec![ollama_model.clone()],
    });
    // Ollama is not yet marked online, so Quick Ask is still on unconfigured Anthropic.
    assert_eq!(state.quick_ask.provider, ProviderKind::Anthropic);
    assert!(state.is_quick_ask_provider_missing_key());

    // Now LocalRuntimesDiscovered arrives and marks Ollama online.
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: vec![DiscoveredRuntimeSummary {
            preset_id: "ollama".into(),
            display_name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: "http://localhost:11434".into(),
            online: true,
            models: vec![ollama_model],
            detected_server: Some("Ollama".into()),
        }],
    });
    assert_eq!(state.quick_ask.provider_id, Some(ollama_id));
    assert_eq!(state.quick_ask.provider, ProviderKind::Ollama);
    assert_eq!(state.quick_ask.model_id, "llama3.2:latest");
    assert!(!state.is_quick_ask_provider_missing_key());
    assert_eq!(
        state.quick_ask.error, None,
        "Stale missing-key error should clear once Quick Ask switches to an online local runtime"
    );
}

#[test]
fn quick_ask_clears_stale_missing_key_error_on_providers_updated_but_preserves_other_errors() {
    let mut state = ShaleUiState::loaded();
    // User explicitly picked OpenAI in Quick Ask while it has no key.
    state.select_quick_ask_model(None, ProviderKind::OpenAi, "gpt-4.1");
    assert!(state.is_quick_ask_provider_missing_key());
    state.quick_ask.error = Some(
        "OpenAI: API key is not configured. Switch models or add a key in Settings → Providers."
            .into(),
    );

    // Adding the OpenAI key via ProvidersUpdated clears the stale missing-key error
    // even when custom_model_selected is true.
    let providers = state.providers.clone();
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: vec![ProviderKind::OpenAi],
        configured_provider_ids: Vec::new(),
        session_only_provider_ids: Vec::new(),
    });
    assert!(!state.is_quick_ask_provider_missing_key());
    assert_eq!(state.quick_ask.error, None);

    // Non-key errors must NOT be cleared by background ModelsUpdated syncs.
    state.quick_ask.error = Some("OpenAI: rate limit exceeded".into());
    let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
        provider_id: None,
        provider: ProviderKind::OpenAi,
        models: Vec::new(),
    });
    assert_eq!(
        state.quick_ask.error.as_deref(),
        Some("OpenAI: rate limit exceeded")
    );
}

#[test]
fn quick_ask_open_is_orthogonal_to_workspace_mode_and_inspector() {
    let mut state = ShaleUiState::default();
    assert!(!state.quick_ask_open);
    assert_eq!(state.mode, AppMode::Chat);
    assert!(state.inspector_collapsed);

    for mode in [AppMode::Chat, AppMode::Arena, AppMode::Settings] {
        state.mode = mode;
        state.quick_ask_open = true;
        assert_eq!(state.mode, mode);
        assert!(state.quick_ask_open);
        assert!(state.inspector_collapsed);
        state.quick_ask_open = false;
        assert_eq!(state.mode, mode);
    }
}

#[test]
fn quick_ask_triggered_core_event_sets_open_quick_ask_effect() {
    let mut state = ShaleUiState::default();
    assert!(!state.quick_ask_open);

    let effect = state.apply_core_event(CoreEvent::QuickAskTriggered);
    assert!(effect.open_quick_ask);
    assert!(effect.reset_scroller.is_none());
    assert!(!effect.scroll_to_end);
}

#[test]
fn quick_ask_hints_name_the_shortcut_that_works() {
    let default = format_global_shortcut_display(DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT);
    let custom = format_global_shortcut_display("Ctrl+Super+K");
    let mut state = ShaleUiState::default();
    assert_eq!(state.quick_ask_shortcut_label(), default);
    assert_eq!(state.quick_ask_shortcut_rows().len(), 1);

    let mut preferences = state.to_preferences();
    preferences.global_quick_ask_shortcut = "Ctrl+Super+K".into();
    state.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
    assert_eq!(state.quick_ask_shortcut_label(), custom);
    assert_eq!(
        state.quick_ask_shortcut_rows(),
        [
            ("Quick Ask Spotlight", custom),
            ("Quick Ask (inside Shale)", default.clone()),
        ]
    );

    // A shortcut that is not allowed stays readable, but no hint offers it.
    let mut preferences = state.to_preferences();
    preferences.global_quick_ask_shortcut = "CmdOrCtrl+Shift+N".into();
    state.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
    assert_eq!(state.global_quick_ask_shortcut, "CmdOrCtrl+Shift+N");
    assert!(
        state
            .saved_shortcut_problem()
            .is_some_and(|problem| problem.contains("New Window"))
    );
    assert_eq!(state.quick_ask_shortcut_label(), default);

    // The portal may grant another shortcut, and saving preferences keeps it.
    let status = |state, shortcut: &str| CoreEvent::GlobalHotkeyStatusUpdated {
        status: GlobalHotkeyStatus {
            state,
            shortcut: shortcut.to_owned(),
            ..GlobalHotkeyStatus::default()
        },
    };
    state.apply_core_event(status(GlobalHotkeyState::Active, "Super+J"));
    let preferences = state.to_preferences();
    state.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
    assert_eq!(state.quick_ask_shortcut_label(), "Super+J");

    // Without a system-wide shortcut, only the one inside Shale works.
    state.apply_core_event(status(GlobalHotkeyState::Degraded, "Super+J"));
    assert_eq!(state.quick_ask_shortcut_label(), default);
}

#[test]
fn quick_ask_collects_reasoning_deltas_and_moves_provisional_text_to_reasoning() {
    let mut state = ShaleUiState::default();
    let other_window = shale_core::WindowId::new();
    state.quick_ask.answered_prompt = Some("Think carefully".into());
    state.quick_ask.active_request_id = Some(1);
    state.quick_ask.is_streaming = true;

    // Empty reasoning delta must not allocate Some("").
    let _ = state.apply_core_event(CoreEvent::QuickAskDelta {
        window_id: state.window_id,
        request_id: 1,
        text_delta: String::new(),
        reasoning_delta: Some(String::new()),
    });
    assert_eq!(state.quick_ask.reasoning, None);

    // Stale window and stale request IDs are ignored.
    let _ = state.apply_core_event(CoreEvent::QuickAskDelta {
        window_id: other_window,
        request_id: 1,
        text_delta: String::new(),
        reasoning_delta: Some("WRONG WINDOW".into()),
    });
    let _ = state.apply_core_event(CoreEvent::QuickAskDelta {
        window_id: state.window_id,
        request_id: 99,
        text_delta: String::new(),
        reasoning_delta: Some("WRONG REQUEST".into()),
    });
    assert_eq!(state.quick_ask.reasoning, None);

    // Live reasoning deltas accumulate and auto-expand while no response text has arrived.
    let _ = state.apply_core_event(CoreEvent::QuickAskDelta {
        window_id: state.window_id,
        request_id: 1,
        text_delta: String::new(),
        reasoning_delta: Some("Step 1. ".into()),
    });
    let _ = state.apply_core_event(CoreEvent::QuickAskDelta {
        window_id: state.window_id,
        request_id: 1,
        text_delta: String::new(),
        reasoning_delta: Some("Step 2.".into()),
    });
    assert_eq!(state.quick_ask.visible_reasoning(), Some("Step 1. Step 2."));
    assert!(state.quick_ask.is_reasoning_expanded());
    assert_eq!(
        state.quick_ask.question_on_screen(),
        Some("Think carefully")
    );

    // Explicit collapse overrides the streaming default.
    state.quick_ask.reasoning_expanded = Some(false);
    assert!(!state.quick_ask.is_reasoning_expanded());

    // Once answer text arrives, default expansion collapses again.
    state.quick_ask.reasoning_expanded = None;
    let _ = state.apply_core_event(CoreEvent::QuickAskDelta {
        window_id: state.window_id,
        request_id: 1,
        text_delta: "Answer.".into(),
        reasoning_delta: None,
    });
    assert!(!state.quick_ask.is_reasoning_expanded());

    // A stopped request keeps late-arriving reasoning deltas.
    state.quick_ask.active_request_id = None;
    state.quick_ask.stopped_request_id = Some(1);
    state.quick_ask.is_streaming = false;
    let _ = state.apply_core_event(CoreEvent::QuickAskDelta {
        window_id: state.window_id,
        request_id: 1,
        text_delta: String::new(),
        reasoning_delta: Some(" Tail.".into()),
    });
    assert_eq!(
        state.quick_ask.visible_reasoning(),
        Some("Step 1. Step 2. Tail.")
    );
    assert_eq!(
        state.quick_ask.question_on_screen(),
        Some("Think carefully")
    );

    // clear_answer wipes both reasoning text and expansion override.
    state.quick_ask.reasoning_expanded = Some(true);
    state.quick_ask.clear_answer();
    assert_eq!(state.quick_ask.reasoning, None);
    assert_eq!(state.quick_ask.reasoning_expanded, None);

    // QuickAskTextWasReasoning moves provisional response into reasoning instead of dropping it.
    state.quick_ask.answered_prompt = Some("DeepSeek question".into());
    state.quick_ask.active_request_id = Some(2);
    state.quick_ask.is_streaming = true;
    let _ = state.apply_core_event(CoreEvent::QuickAskDelta {
        window_id: state.window_id,
        request_id: 2,
        text_delta: "\nProvisional reasoning".into(),
        reasoning_delta: None,
    });
    let _ = state.apply_core_event(CoreEvent::QuickAskTextWasReasoning {
        window_id: other_window,
        request_id: 2,
    });
    assert_eq!(state.quick_ask.response, "\nProvisional reasoning");
    assert_eq!(state.quick_ask.reasoning, None);

    let _ = state.apply_core_event(CoreEvent::QuickAskTextWasReasoning {
        window_id: state.window_id,
        request_id: 2,
    });
    assert_eq!(state.quick_ask.response, "");
    assert_eq!(
        state.quick_ask.visible_reasoning(),
        Some("Provisional reasoning")
    );
    assert_eq!(
        state.quick_ask.question_on_screen(),
        Some("DeepSeek question")
    );
}
