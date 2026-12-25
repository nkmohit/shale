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

#[test]
fn quick_ask_history_preserves_full_metadata_and_skips_empty_or_unasked() {
    let mut state = ShaleUiState::loaded();
    let window_id = state.window_id;
    let custom_pid = shale_core::ProviderId::new();
    let preset_id = shale_core::PresetId::new();
    let params = shale_core::ModelParams {
        temperature: Some(0.35),
        max_tokens: Some(512),
        ..shale_core::ModelParams::default()
    };
    let source = crate::selection::AnswerSource {
        preset_id: Some(preset_id),
        model: shale_core::ModelBinding {
            provider_id: Some(custom_pid),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "reasoner-x".into(),
            endpoint: None,
            chosen_by_user: true,
            scanned_url: None,
        },
        params,
    };
    let usage = shale_core::TokenUsage {
        input_tokens: 40,
        output_tokens: 80,
        cached_tokens: 5,
        reasoning_tokens: 24,
        ..shale_core::TokenUsage::default()
    };
    let latency = shale_core::ResponseLatency::from_metrics(55, 420, 90);
    let pricing = shale_core::ReplyPricing::Rates(shale_core::ModelPricing {
        input_per_million_usd: 1.5,
        output_per_million_usd: 6.0,
        cached_input_per_million_usd: None,
        cache_write_input_per_million_usd: None,
        long_context: None,
    });

    // Unasked or whitespace-only prompts are never archived.
    state.quick_ask.prompt = "Draft not sent".into();
    assert_eq!(state.quick_ask.archive_and_clear_answer(window_id), None);
    state.quick_ask.answered_prompt = Some("   ".into());
    state.quick_ask.response = "ignore".into();
    assert_eq!(state.quick_ask.archive_and_clear_answer(window_id), None);
    assert!(state.quick_ask.history.is_empty());

    // Populate a rich completed exchange and archive it.
    state.quick_ask.prompt = "Explain WAL checkpoints".into();
    state.quick_ask.answered_prompt = Some("Explain WAL checkpoints".into());
    state.quick_ask.answered_by = Some(Box::new(source.clone()));
    state.quick_ask.provider_id = Some(custom_pid);
    state.quick_ask.provider = ProviderKind::OpenAiCompatible;
    state.quick_ask.model_id = "reasoner-x".into();
    state.quick_ask.custom_model_selected = true;
    state.quick_ask.response = "Checkpoints copy frames back to the main DB.\nSecond line.".into();
    state.quick_ask.reasoning = Some("Compare passive and truncate modes.".into());
    state.quick_ask.reasoning_expanded = Some(true);
    state.quick_ask.usage = Some(usage);
    state.quick_ask.latency = Some(latency);
    state.quick_ask.pricing = Some(pricing);
    state.quick_ask.response_status = Some(shale_core::MessageStatus::Complete);

    let archived_id = state
        .quick_ask
        .archive_and_clear_answer(window_id)
        .expect("completed exchange should archive");
    // Double archive is a no-op and clear_answer preserves history.
    assert_eq!(state.quick_ask.archive_and_clear_answer(window_id), None);
    state.quick_ask.clear_answer();
    assert_eq!(state.quick_ask.history.len(), 1);

    let entry = &state.quick_ask.history[0];
    assert_eq!(entry.id, archived_id);
    assert_eq!(entry.prompt, "Explain WAL checkpoints");
    assert_eq!(
        entry.response,
        "Checkpoints copy frames back to the main DB.\nSecond line."
    );
    assert_eq!(
        entry.reasoning.as_deref(),
        Some("Compare passive and truncate modes.")
    );
    assert_eq!(entry.reasoning_expanded, Some(true));
    assert_eq!(entry.answered_by.as_deref(), Some(&source));
    assert_eq!(entry.provider_id, Some(custom_pid));
    assert_eq!(entry.provider, ProviderKind::OpenAiCompatible);
    assert_eq!(entry.model_id, "reasoner-x");
    assert!(entry.custom_model_selected);
    assert_eq!(entry.usage, Some(usage));
    assert_eq!(entry.latency, Some(latency));
    assert_eq!(entry.pricing, Some(pricing));
    assert_eq!(
        entry.response_status,
        Some(shale_core::MessageStatus::Complete)
    );
    assert!(entry.has_promotable_answer());
    assert_eq!(
        entry.preview_text().as_deref(),
        Some("Checkpoints copy frames back to the main DB.")
    );

    // Undo restores all metadata cleanly and removes the entry from history.
    let restored = state
        .quick_ask
        .undo_last_dismiss(window_id)
        .expect("undo restores archived entry");
    assert_eq!(restored.id, archived_id);
    assert!(state.quick_ask.history.is_empty());
    assert_eq!(state.quick_ask.answered_by.as_deref(), Some(&source));
    assert_eq!(state.quick_ask.usage, Some(usage));
    assert_eq!(state.quick_ask.latency, Some(latency));
    assert_eq!(state.quick_ask.pricing, Some(pricing));
    assert_eq!(state.quick_ask.reasoning_expanded, Some(true));
}

#[test]
fn quick_ask_history_is_bounded_and_restore_swaps_without_evicting() {
    let mut state = ShaleUiState::default();
    let window_id = state.window_id;
    let total = super::super::MAX_QUICK_ASK_HISTORY + 5;
    for i in 0..total {
        state.quick_ask.answered_prompt = Some(format!("Question {i}"));
        state.quick_ask.response = format!("Answer {i}");
        state.quick_ask.response_status = Some(shale_core::MessageStatus::Complete);
        assert!(
            state
                .quick_ask
                .archive_and_clear_answer(window_id)
                .is_some()
        );
    }
    assert_eq!(
        state.quick_ask.history.len(),
        super::super::MAX_QUICK_ASK_HISTORY
    );
    assert_eq!(
        state.quick_ask.history.front().map(|e| e.prompt.as_str()),
        Some("Question 24")
    );
    assert_eq!(
        state.quick_ask.history.back().map(|e| e.prompt.as_str()),
        Some("Question 5")
    );

    // Restoring the oldest entry while a new exchange is active swaps without dropping any entry.
    state.quick_ask.answered_prompt = Some("Active question".into());
    state.quick_ask.response = "Active answer".into();
    state.quick_ask.response_status = Some(shale_core::MessageStatus::Complete);
    let oldest_id = state
        .quick_ask
        .history
        .back()
        .expect("history populated")
        .id;
    let restored = state
        .quick_ask
        .restore_history_entry(window_id, oldest_id, false, None)
        .expect("oldest entry restored");
    assert_eq!(restored.prompt, "Question 5");
    assert_eq!(
        state.quick_ask.answered_prompt.as_deref(),
        Some("Question 5")
    );
    assert_eq!(
        state.quick_ask.history.len(),
        super::super::MAX_QUICK_ASK_HISTORY
    );
    assert_eq!(
        state.quick_ask.history.front().map(|e| e.prompt.as_str()),
        Some("Active question")
    );
    assert_eq!(
        state.quick_ask.history.back().map(|e| e.prompt.as_str()),
        Some("Question 6")
    );

    // Removing entries clamps history_selected and closing clears cleanly.
    state.quick_ask.history_open = true;
    state.quick_ask.history_selected = state.quick_ask.history.len() - 1;
    let last_id = state.quick_ask.history.back().expect("non-empty").id;
    assert!(state.quick_ask.remove_history_entry(last_id));
    assert_eq!(
        state.quick_ask.history_selected,
        state.quick_ask.history.len() - 1
    );
    state.quick_ask.clear_history();
    assert!(state.quick_ask.history.is_empty());
    assert!(!state.quick_ask.history_open);
    assert_eq!(state.quick_ask.history_selected, 0);
}

#[test]
fn quick_ask_history_receives_late_deltas_and_completion_metadata_after_stop() {
    let mut state = ShaleUiState::default();
    let window_id = state.window_id;
    let other_window = shale_core::WindowId::new();

    state.quick_ask.answered_prompt = Some("Mid-stream dismiss".into());
    state.quick_ask.active_request_id = Some(7);
    state.quick_ask.is_streaming = true;
    state.quick_ask.response = "\nInitial thought".into();
    let entry_id = state
        .quick_ask
        .archive_and_clear_answer_with(window_id, true, Some(7))
        .expect("mid-stream exchange archived");
    assert_eq!(
        state.quick_ask.history[0].response_status,
        Some(shale_core::MessageStatus::Cancelled)
    );
    assert!(state.quick_ask.history[0].was_streaming);

    // Wrong window and wrong request must not touch the entry.
    let _ = state.apply_core_event(CoreEvent::QuickAskDelta {
        window_id: other_window,
        request_id: 7,
        text_delta: "WRONG".into(),
        reasoning_delta: Some("WRONG".into()),
    });
    let _ = state.apply_core_event(CoreEvent::QuickAskTextWasReasoning {
        window_id,
        request_id: 8,
    });
    assert_eq!(state.quick_ask.history[0].response, "\nInitial thought");

    // Matching TextWasReasoning and late deltas attach cleanly.
    let _ = state.apply_core_event(CoreEvent::QuickAskTextWasReasoning {
        window_id,
        request_id: 7,
    });
    let _ = state.apply_core_event(CoreEvent::QuickAskDelta {
        window_id,
        request_id: 7,
        text_delta: "Final partial".into(),
        reasoning_delta: Some(" + tail".into()),
    });
    let entry = &state.quick_ask.history[0];
    assert_eq!(entry.id, entry_id);
    assert_eq!(entry.response, "Final partial");
    assert_eq!(entry.reasoning.as_deref(), Some("Initial thought + tail"));

    // Late completion attaches usage/latency/pricing/status and stops tracking further events.
    let usage = shale_core::TokenUsage {
        input_tokens: 12,
        output_tokens: 19,
        cached_tokens: 0,
        reasoning_tokens: 7,
        ..shale_core::TokenUsage::default()
    };
    let latency = shale_core::ResponseLatency::from_metrics(30, 210, 44);
    let pricing = shale_core::ReplyPricing::Rates(shale_core::ModelPricing {
        input_per_million_usd: 1.0,
        output_per_million_usd: 2.0,
        cached_input_per_million_usd: None,
        cache_write_input_per_million_usd: None,
        long_context: None,
    });
    let _ = state.apply_core_event(CoreEvent::QuickAskCompleted {
        window_id,
        request_id: 7,
        usage: Some(usage),
        latency: Some(latency),
        pricing: Some(pricing),
        status: shale_core::MessageStatus::Complete,
    });
    let _ = state.apply_core_event(CoreEvent::QuickAskDelta {
        window_id,
        request_id: 7,
        text_delta: " IGNORED AFTER DONE".into(),
        reasoning_delta: None,
    });
    let entry = &state.quick_ask.history[0];
    assert_eq!(entry.stopped_request, None);
    assert_eq!(entry.usage, Some(usage));
    assert_eq!(entry.latency, Some(latency));
    assert_eq!(entry.pricing, Some(pricing));
    assert_eq!(entry.response, "Final partial");
    assert!(entry.has_promotable_answer());
}

#[test]
fn quick_ask_sync_model_keeps_visible_recalled_answer_model() {
    let mut state = ShaleUiState::loaded();
    let window_id = state.window_id;
    state.active_provider = ProviderKind::Anthropic;
    state.active_model_id = "claude-sonnet-4-20250514".into();
    state.quick_ask.provider = ProviderKind::OpenAi;
    state.quick_ask.model_id = "gpt-4.1".into();
    state.quick_ask.custom_model_selected = false;
    state.quick_ask.answered_prompt = Some("Recalled question".into());
    state.quick_ask.response = "Recalled answer".into();
    state.quick_ask.response_status = Some(shale_core::MessageStatus::Complete);
    assert!(
        state
            .quick_ask
            .archive_and_clear_answer(window_id)
            .is_some()
    );
    assert!(state.quick_ask.undo_last_dismiss(window_id).is_some());
    assert!(state.quick_ask.showing_recalled_answer);

    state.sync_quick_ask_model();
    assert_eq!(state.quick_ask.provider, ProviderKind::OpenAi);
    assert_eq!(state.quick_ask.model_id, "gpt-4.1");

    state.quick_ask.clear_answer();
    assert!(!state.quick_ask.showing_recalled_answer);
    state.sync_quick_ask_model();
    assert_eq!(state.quick_ask.provider, ProviderKind::Anthropic);
    assert_eq!(state.quick_ask.model_id, "claude-sonnet-4-20250514");
}
