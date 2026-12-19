use std::sync::Arc;

use super::chat::MAX_CACHED_MESSAGE_TEXTS;
use super::*;
use chrono::{Duration, Utc};
use serde_json::json;
use shale_core::{
    AppPreferences, ArenaColumn, ArenaSession, Conversation, ConversationId, ConversationSummary,
    ConversationTree, CoreEvent, DiscoveredRuntimeSummary, Folder, GlobalHotkeyState,
    GlobalHotkeyStatus, MAX_ARENA_COLUMNS, Message, MessageStatus, ModelInfo, ModelParams,
    NotificationLevel, ProviderConfig, ProviderId, ProviderKind, TokenUsage, ToolCallRecord,
};

fn sample_model(id: &str, provider_kind: ProviderKind) -> ModelInfo {
    ModelInfo {
        id: id.into(),
        display_name: id.into(),
        provider_kind,
        context_window: 128_000,
        max_output_tokens: 8_192,
        supports_vision: false,
        supports_tools: true,
        supports_reasoning: false,
        pricing: None,
    }
}

#[test]
fn format_model_count_uses_exact_singular_and_plural() {
    assert_eq!(format_model_count(0), "0 models");
    assert_eq!(format_model_count(1), "1 model");
    assert_eq!(format_model_count(2), "2 models");
    assert_eq!(format_model_count(4), "4 models");
}

#[test]
fn fallback_models_updated_never_marks_ollama_detected() {
    let mut state = ShaleUiState::default();
    let ollama_cfg = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::Ollama)
        .cloned()
        .expect("default Ollama provider config");

    assert!(!state.local_ollama_detected);
    assert!(!state.is_local_provider_online(ProviderKind::Ollama));
    assert_eq!(state.local_provider_model_count(&ollama_cfg), 0);
    assert_eq!(
        state.provider_status_badge(&ollama_cfg),
        "Local · Not detected"
    );

    // Startup emits the static fallback catalog via ModelsUpdated; Ollama must remain offline.
    let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
        provider_id: None,
        provider: ProviderKind::Ollama,
        models: vec![sample_model("llama3.3:70b", ProviderKind::Ollama)],
    });
    assert!(!state.local_ollama_detected);
    assert!(!state.is_local_provider_online(ProviderKind::Ollama));
    assert_eq!(
        state.provider_status_badge(&ollama_cfg),
        "Local · Not detected"
    );

    // Real probe finding 1 online Ollama model marks it detected with singular "1 model".
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: vec![DiscoveredRuntimeSummary {
            preset_id: "ollama".into(),
            display_name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: "http://127.0.0.1:11434".into(),
            online: true,
            models: vec![sample_model("llama3.3:70b", ProviderKind::Ollama)],
            detected_server: Some("Ollama".into()),
        }],
    });
    assert!(state.local_ollama_detected);
    assert!(state.is_local_provider_online(ProviderKind::Ollama));
    assert_eq!(state.provider_status_badge(&ollama_cfg), "Local · 1 model");

    // Probe finding 2 online models uses plural "2 models".
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: vec![DiscoveredRuntimeSummary {
            preset_id: "ollama".into(),
            display_name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: "http://127.0.0.1:11434".into(),
            online: true,
            models: vec![
                sample_model("llama3.3:70b", ProviderKind::Ollama),
                sample_model("qwen2.5-coder:32b", ProviderKind::Ollama),
            ],
            detected_server: Some("Ollama".into()),
        }],
    });
    assert_eq!(state.provider_status_badge(&ollama_cfg), "Local · 2 models");

    // Subsequent scan when Ollama stops resets detection back to offline.
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: Vec::new(),
    });
    assert!(!state.local_ollama_detected);
    assert_eq!(
        state.provider_status_badge(&ollama_cfg),
        "Local · Not detected"
    );
}

#[test]
fn volatile_secret_store_shows_session_only_badge_instead_of_keychain() {
    let mut state = ShaleUiState::default();
    let custom_id = ProviderId::new();
    let custom_cfg = ProviderConfig {
        id: custom_id,
        kind: ProviderKind::OpenAiCompatible,
        display_name: "Groq".into(),
        base_url: "https://api.groq.com/openai/v1".into(),
        enabled: true,
        keychain_account: "provider:groq".into(),
    };
    state.providers.push(custom_cfg.clone());
    state.configured_provider_ids.push(custom_id);
    state.models_by_provider_id.insert(
        custom_id,
        vec![
            sample_model("m1", ProviderKind::OpenAiCompatible),
            sample_model("m2", ProviderKind::OpenAiCompatible),
            sample_model("m3", ProviderKind::OpenAiCompatible),
            sample_model("m4", ProviderKind::OpenAiCompatible),
        ],
    );

    // Default persistent keychain mode
    assert_eq!(
        state.provider_status_badge(&custom_cfg),
        "Keychain · 4 models"
    );

    // Volatile memory fallback switches badge to "Session only"
    let _ = state.apply_core_event(CoreEvent::SecretStoreStatusChanged {
        volatile: true,
        reason: Some("no secret service daemon".into()),
    });
    assert!(state.secret_store_volatile);
    assert_eq!(
        state.provider_status_badge(&custom_cfg),
        "Session only · 4 models"
    );

    // Singular 1 model check in session-only mode
    state.models_by_provider_id.insert(
        custom_id,
        vec![sample_model("m1", ProviderKind::OpenAiCompatible)],
    );
    assert_eq!(
        state.provider_status_badge(&custom_cfg),
        "Session only · 1 model"
    );

    // Restoring keychain mode switches back to "Keychain · 1 model"
    let _ = state.apply_core_event(CoreEvent::SecretStoreStatusChanged {
        volatile: false,
        reason: None,
    });
    assert_eq!(
        state.provider_status_badge(&custom_cfg),
        "Keychain · 1 model"
    );
}

#[test]
fn find_case_insensitive_ranges_counts_multiple_occurrences_and_handles_unicode() {
    let text = "Verified once, VERIFIED twice, verified thrice.";
    let ranges = find_case_insensitive_ranges(text, "verified");
    assert_eq!(ranges.len(), 3);
    let slices: Vec<&str> = ranges.iter().map(|r| &text[r.clone()]).collect();
    assert_eq!(slices, vec!["Verified", "VERIFIED", "verified"]);

    // Non-overlapping matches
    assert_eq!(find_case_insensitive_ranges("aaaa", "aa"), vec![0..2, 2..4]);

    // Unicode case-folding that changes UTF-8 byte length ('İ' = 2 bytes -> "i\u{307}" = 3 bytes)
    let unicode = "İstanbul café ÉCLAIR — istanbul";
    let ist_ranges = find_case_insensitive_ranges(unicode, "istanbul");
    // Lowercase of 'İ' is "i\u{307}", so ASCII "istanbul" matches the second occurrence cleanly
    // and every returned range must be a valid UTF-8 boundary.
    assert_eq!(ist_ranges.len(), 1);
    assert_eq!(&unicode[ist_ranges[0].clone()], "istanbul");

    let ist_dotted = find_case_insensitive_ranges(unicode, "İSTANBUL");
    assert_eq!(ist_dotted.len(), 1);
    assert_eq!(&unicode[ist_dotted[0].clone()], "İstanbul");

    let eclair = find_case_insensitive_ranges(unicode, "éclair");
    assert_eq!(eclair.len(), 1);
    assert_eq!(&unicode[eclair[0].clone()], "ÉCLAIR");

    // Empty / whitespace query produces no matches
    assert!(find_case_insensitive_ranges(text, "   ").is_empty());
}

#[test]
fn recompute_in_chat_find_matches_counts_every_occurrence_across_messages_and_reasoning() {
    let conv = Conversation::new("Find occurrence count test");
    let conv_id = conv.id;
    let m0 = Message::user(
        conv_id,
        None,
        "First verified item and second VERIFIED item.",
    );
    let mut m1 = Message::assistant(
        conv_id,
        Some(m0.id),
        ProviderKind::Anthropic,
        DEFAULT_MODEL_ID,
        "Body verified #1, verified #2, and VERIFIED #3.",
        MessageStatus::Complete,
    );
    m1.reasoning = Some("Thought step: verified in reasoning.".into());
    let m2 = Message::user(conv_id, Some(m1.id), "Final verified check.");

    let m0_id = m0.id;
    let m1_id = m1.id;
    let tree =
        ConversationTree::from_messages(conv, vec![m0, m1, m2]).expect("valid conversation tree");

    let mut state = ShaleUiState {
        active_tree: Some(tree),
        in_chat_find_open: true,
        in_chat_find_query: "verified".into(),
        ..ShaleUiState::default()
    };
    state.recompute_in_chat_find_matches();

    // 2 (m0 content) + 1 (m1 reasoning) + 3 (m1 content) + 1 (m2 content) = 7 occurrences across 3 messages
    assert_eq!(state.in_chat_find_matches.len(), 7);
    assert_eq!(state.in_chat_find_matched_rows, vec![0, 1, 2]);
    assert_eq!(
        state.in_chat_find_matches_by_message.get(&m0_id),
        Some(&(0..2))
    );
    assert_eq!(
        state.in_chat_find_matches_by_message.get(&m1_id),
        Some(&(2..6))
    );
    assert_eq!(state.in_chat_find_current, 0);
    assert_eq!(state.highlighted_message_id, Some(m0_id));

    assert_eq!(state.in_chat_find_matches[0].row_ix, 0);
    assert_eq!(
        state.in_chat_find_matches[0].field,
        InChatFindField::Content
    );
    assert_eq!(state.in_chat_find_matches[1].row_ix, 0);
    assert_eq!(
        state.in_chat_find_matches[1].field,
        InChatFindField::Content
    );
    assert!(state.in_chat_find_matches[0].end <= state.in_chat_find_matches[1].start);

    assert_eq!(state.in_chat_find_matches[2].row_ix, 1);
    assert_eq!(
        state.in_chat_find_matches[2].field,
        InChatFindField::Reasoning
    );
    assert_eq!(state.in_chat_find_matches[3].row_ix, 1);
    assert_eq!(
        state.in_chat_find_matches[3].field,
        InChatFindField::Content
    );
    assert_eq!(state.in_chat_find_matches[4].row_ix, 1);
    assert_eq!(state.in_chat_find_matches[5].row_ix, 1);
    assert_eq!(state.in_chat_find_matches[6].row_ix, 2);

    let m1_reasoning = state.in_chat_find_matches_for_message(m1_id, InChatFindField::Reasoning);
    assert_eq!(m1_reasoning.len(), 1);
    assert_eq!(m1_reasoning[0].0, 2);

    let m1_content = state.in_chat_find_matches_for_message(m1_id, InChatFindField::Content);
    assert_eq!(m1_content.len(), 3);
    assert_eq!(
        m1_content.iter().map(|(ix, _)| *ix).collect::<Vec<_>>(),
        vec![3, 4, 5]
    );
}

#[test]
fn find_case_insensitive_ranges_matches_greek_final_sigma_and_non_ascii_fast_path() {
    // Uppercase Greek "ΟΔΟΣ" must match both "ΟΔΟΣ" and lowercase final-sigma "οδος"
    let greek = "ΟΔΟΣ και οδος και Οδος";
    let upper_query = find_case_insensitive_ranges(greek, "ΟΔΟΣ");
    let upper_slices: Vec<&str> = upper_query.iter().map(|r| &greek[r.clone()]).collect();
    assert_eq!(upper_slices, vec!["ΟΔΟΣ", "οδος", "Οδος"]);

    let lower_query = find_case_insensitive_ranges(greek, "οδος");
    let lower_slices: Vec<&str> = lower_query.iter().map(|r| &greek[r.clone()]).collect();
    assert_eq!(lower_slices, vec!["ΟΔΟΣ", "οδος", "Οδος"]);

    // Exact self-match on "ΟΔΟΣ"
    assert_eq!(
        find_case_insensitive_ranges("ΟΔΟΣ", "ΟΔΟΣ"),
        vec![0.."ΟΔΟΣ".len()]
    );
    assert_eq!(
        find_case_insensitive_ranges("οδος", "ΟΔΟΣ"),
        vec![0.."οδος".len()]
    );

    // Common LLM non-ASCII punctuation & emoji (1:1 same-byte-length fast path, no byte_map)
    let llm_text = "Here’s a summary — Verified 🦀 and VERIFIED…";
    let llm_ranges = find_case_insensitive_ranges(llm_text, "verified");
    let llm_slices: Vec<&str> = llm_ranges.iter().map(|r| &llm_text[r.clone()]).collect();
    assert_eq!(llm_slices, vec!["Verified", "VERIFIED"]);
}

#[test]
fn quick_ask_defaults_to_active_model_or_first_configured_provider() {
    let mut state = ShaleUiState::default();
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
            supports_vision: true,
            supports_tools: true,
            supports_reasoning: false,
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
    let mut state = ShaleUiState::default();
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
            supports_vision: false,
            supports_tools: true,
            supports_reasoning: false,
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
    let mut state = ShaleUiState::default();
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
        supports_vision: false,
        supports_tools: true,
        supports_reasoning: false,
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
    let mut state = ShaleUiState::default();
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
fn perf_metrics_defaults_honestly_without_hardcoded_fps_and_chip_off_by_default() {
    let perf = PerfMetrics::default();
    assert_eq!(perf.fps, None);
    assert_eq!(perf.frame_time_ms, None);
    assert_eq!(perf.p95_frame_ms, None);
    assert_eq!(perf.fps_label(), "--");
    assert_eq!(perf.rss_label(), "-- MB");
    assert_eq!(perf.summary_label(), "Performance: -- MB · --");

    assert!(!ShaleUiState::default().show_perf_chip);
    assert!(!demo_showcase_state().show_perf_chip);
    assert!(!AppPreferences::default().show_perf_chip);
}

#[test]
fn frame_timing_tracker_measures_rolling_fps_and_p95_and_ignores_stale_gaps() {
    let mut tracker = FrameTimingTracker::new();
    assert_eq!(tracker.snapshot(), (None, None, None));

    let t0 = std::time::Instant::now();
    // First timestamp only sets the baseline; no interval yet.
    assert!(!tracker.record_frame_at(t0));
    assert_eq!(tracker.sample_count(), 0);
    assert_eq!(tracker.snapshot(), (None, None, None));

    // 19 frames at 16ms (~62.5 fps) + 1 slow frame at 50ms -> 20 samples.
    let mut cur = t0;
    for _ in 0..19 {
        cur += std::time::Duration::from_millis(16);
        assert!(tracker.record_frame_at(cur));
    }
    cur += std::time::Duration::from_millis(50);
    assert!(tracker.record_frame_at(cur));
    assert_eq!(tracker.sample_count(), 20);

    let (fps, avg_ms, p95_ms) = tracker.snapshot();
    let expected_avg = (19.0 * 16.0 + 50.0) / 20.0; // 17.7 ms
    assert!((avg_ms.unwrap() - expected_avg).abs() < 0.05);
    assert!((fps.unwrap() - (1000.0 / expected_avg)).abs() < 0.2);
    // 95th percentile of 20 samples: ceil(20 * 0.95) - 1 = 18 -> 19th sorted element (16ms)
    assert!((p95_ms.unwrap() - 16.0).abs() < 0.05);

    // Huge suspend/idle gap (> 2s) and zero-duration tick are ignored.
    cur += std::time::Duration::from_secs(5);
    assert!(!tracker.record_frame_at(cur));
    assert!(!tracker.record_frame_at(cur));
    assert_eq!(tracker.sample_count(), 20);

    // Rolling window caps at 60 samples and evicts old intervals.
    for _ in 0..60 {
        cur += std::time::Duration::from_millis(10);
        assert!(tracker.record_frame_at(cur));
    }
    assert_eq!(tracker.sample_count(), 60);
    let (fps, avg_ms, p95_ms) = tracker.snapshot();
    assert!((fps.unwrap() - 100.0).abs() < 0.5);
    assert!((avg_ms.unwrap() - 10.0).abs() < 0.05);
    assert!((p95_ms.unwrap() - 10.0).abs() < 0.05);

    // Publishing throttle allows immediate first publish, then respects min_interval.
    assert!(tracker.should_publish(cur, std::time::Duration::from_millis(250)));
    assert!(!tracker.should_publish(
        cur + std::time::Duration::from_millis(100),
        std::time::Duration::from_millis(250),
    ));
    assert!(tracker.should_publish(
        cur + std::time::Duration::from_millis(250),
        std::time::Duration::from_millis(250),
    ));

    // Reset clears all samples cleanly.
    tracker.reset();
    assert_eq!(tracker.sample_count(), 0);
    assert_eq!(tracker.snapshot(), (None, None, None));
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
fn toast_auto_dismiss_durations_and_hover_pause() {
    let mut state = ShaleUiState::default();
    state.push_notification(NotificationLevel::Success, "Saved", "Settings saved");
    state.push_notification(NotificationLevel::Warning, "Rate limit", "Slow down");
    state.push_notification(NotificationLevel::Error, "Stream error", "HTTP 503");

    assert_eq!(state.notifications.len(), 3);
    let success_id = state.notifications[0].id;
    assert_eq!(
        state.notifications[0].remaining_ms,
        Some(TOAST_INFO_DURATION_MS)
    );
    assert_eq!(
        state.notifications[1].remaining_ms,
        Some(TOAST_WARNING_DURATION_MS)
    );
    assert_eq!(
        state.notifications[2].remaining_ms,
        Some(TOAST_ERROR_DURATION_MS)
    );

    // Pause the Success toast (simulating pointer hover).
    assert!(state.set_notification_paused(success_id, true));
    assert!(!state.advance_notification_timers(4_000));
    // Success was paused so it remains with full 4_000ms; Warning & Error ticked down.
    assert_eq!(state.notifications.len(), 3);
    assert_eq!(state.notifications[0].remaining_ms, Some(4_000));
    assert_eq!(state.notifications[1].remaining_ms, Some(4_000));
    assert_eq!(state.notifications[2].remaining_ms, Some(11_000));

    // Unpause Success and advance 4_000ms -> both Success and Warning expire; Error remains.
    assert!(state.set_notification_paused(success_id, false));
    assert!(state.advance_notification_timers(4_000));
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].title, "Stream error");
    assert_eq!(state.notifications[0].remaining_ms, Some(7_000));

    // Advance remaining 7_000ms -> Error expires and stack is empty.
    assert!(state.advance_notification_timers(7_000));
    assert!(state.notifications.is_empty());
    assert!(!state.has_expiring_notifications());
}

#[test]
fn toast_coalescing_deduplicates_identical_toasts_and_increments_count() {
    let mut state = ShaleUiState::default();
    for _ in 0..4 {
        state.push_notification(
            NotificationLevel::Error,
            "Stream error",
            "API key is not configured",
        );
    }
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].count, 4);
    assert_eq!(
        state.notifications[0].remaining_ms,
        Some(TOAST_ERROR_DURATION_MS)
    );

    // Distinct messages remain separate toasts.
    state.push_notification(NotificationLevel::Error, "Stream error", "HTTP 502");
    assert_eq!(state.notifications.len(), 2);
    assert_eq!(state.notifications[0].count, 4);
    assert_eq!(state.notifications[1].count, 1);

    // Coalescing a paused toast moves it to the end and resets paused = false.
    let first_id = state.notifications[0].id;
    assert!(state.set_notification_paused(first_id, true));
    assert!(state.notifications[0].paused);
    state.push_notification(
        NotificationLevel::Error,
        "Stream error",
        "API key is not configured",
    );
    assert_eq!(state.notifications.len(), 2);
    assert_eq!(state.notifications[1].id, first_id);
    assert_eq!(state.notifications[1].count, 5);
    assert!(
        !state.notifications[1].paused,
        "coalescing must reset paused so a reordered toast never stays stuck"
    );
}

#[test]
fn refresh_models_progress_toast_resolves_on_models_updated_and_on_error() {
    let mut state = ShaleUiState::default();
    let provider_cfg = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::OpenAi)
        .cloned()
        .expect("default providers include OpenAI");

    // Startup ModelsUpdated without an active refresh toast must NOT push a toast.
    let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
        provider_id: Some(provider_cfg.id),
        provider: ProviderKind::OpenAi,
        models: Vec::new(),
    });
    assert!(state.notifications.is_empty());

    // Clicking Models pushes a keyed progress toast.
    let key = ShaleUiState::refresh_models_toast_key(provider_cfg.id);
    state.upsert_keyed_notification(
        key.clone(),
        NotificationLevel::Info,
        "Refreshing models",
        format!("Querying {} catalog", provider_cfg.display_name),
        Some(TOAST_PROGRESS_DURATION_MS),
    );
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].title, "Refreshing models");

    // ModelsUpdated replaces the progress toast in place with a Success toast.
    let sample_models: Vec<ModelInfo> = (0..4)
        .map(|idx| ModelInfo {
            id: format!("model-{idx}"),
            display_name: format!("Model {idx}"),
            provider_kind: ProviderKind::OpenAi,
            context_window: 128_000,
            max_output_tokens: 4_096,
            supports_vision: false,
            supports_tools: true,
            supports_reasoning: false,
            pricing: None,
        })
        .collect();
    let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
        provider_id: Some(provider_cfg.id),
        provider: ProviderKind::OpenAi,
        models: sample_models,
    });
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].level, NotificationLevel::Success);
    assert_eq!(state.notifications[0].title, "Models refreshed");
    assert!(state.notifications[0].message.contains("4 models"));
    assert_eq!(state.notifications[0].key, None);
    assert_eq!(
        state.notifications[0].remaining_ms,
        Some(TOAST_INFO_DURATION_MS)
    );

    // Now test refresh failure replacing the progress toast cleanly.
    state.notifications.clear();
    state.upsert_keyed_notification(
        key,
        NotificationLevel::Info,
        "Refreshing models",
        format!("Querying {} catalog", provider_cfg.display_name),
        Some(TOAST_PROGRESS_DURATION_MS),
    );
    let _ = state.apply_core_event(CoreEvent::Notification {
        level: NotificationLevel::Warning,
        title: format!("{} Model Refresh Failed", provider_cfg.display_name),
        message: "HTTP 401 Unauthorized".into(),
    });
    assert_eq!(state.notifications.len(), 1);
    assert_eq!(state.notifications[0].level, NotificationLevel::Warning);
    assert_eq!(
        state.notifications[0].title,
        format!("{} Model Refresh Failed", provider_cfg.display_name)
    );
    assert_eq!(state.notifications[0].key, None);
}

#[test]
fn select_preset_slot_supports_slots_6_through_9() {
    let mut state = ShaleUiState::default();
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
            default_model: Some(format!("gpt-slot-{slot}")),
            default_params: ModelParams::default(),
            enabled_mcp_servers: Vec::new(),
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
fn responsive_inspector_auto_collapses_below_breakpoint_and_respects_manual_toggles() {
    let mut state = ShaleUiState::default();
    // Inspector is hidden by default across all viewports.
    assert!(state.inspector_collapsed);
    assert!(state.effective_inspector_collapsed_for_width(1440.0));
    assert!(state.effective_inspector_collapsed_for_width(1024.0));

    // Opening while wide should NOT pin the inspector open for narrow widths.
    state.toggle_inspector_for_width(1440.0);
    assert!(!state.inspector_collapsed);
    assert!(!state.inspector_user_pinned_open);
    assert!(!state.effective_inspector_collapsed_for_width(1440.0));
    assert!(state.effective_inspector_collapsed_for_width(1024.0));

    // Closing and re-opening while wide keeps narrow auto-collapse intact.
    state.toggle_inspector_for_width(1440.0);
    assert!(state.inspector_collapsed);
    assert!(state.effective_inspector_collapsed_for_width(1440.0));
    assert!(state.effective_inspector_collapsed_for_width(1024.0));

    state.toggle_inspector_for_width(1440.0);
    assert!(!state.inspector_collapsed);
    assert!(!state.inspector_user_pinned_open);
    assert!(!state.effective_inspector_collapsed_for_width(1440.0));
    assert!(state.effective_inspector_collapsed_for_width(1024.0));

    // Manually opening while narrow pins it open across narrow resizes.
    state.toggle_inspector_for_width(1024.0);
    assert!(!state.inspector_collapsed);
    assert!(state.inspector_user_pinned_open);
    assert!(!state.effective_inspector_collapsed_for_width(1024.0));
    assert!(!state.effective_inspector_collapsed_for_width(900.0));

    // Widening past the breakpoint clears the narrow pin so shrinking again auto-hides.
    state.sync_responsive_inspector_for_width(1440.0);
    assert!(!state.inspector_user_pinned_open);
    assert!(!state.effective_inspector_collapsed_for_width(1440.0));
    assert!(state.effective_inspector_collapsed_for_width(1024.0));

    // Manually closing while wide stays closed across narrow and wide resizes.
    state.toggle_inspector_for_width(1440.0);
    state.sync_responsive_inspector_for_width(1024.0);
    state.sync_responsive_inspector_for_width(1440.0);
    assert!(state.effective_inspector_collapsed_for_width(1024.0));
    assert!(state.effective_inspector_collapsed_for_width(1440.0));
}

#[test]
fn format_branch_preview_strips_markdown_syntax_and_truncates() {
    assert_eq!(
        format_branch_preview("### Variable-Height Virtualized List", 64),
        "Variable-Height Virtualized List"
    );
    assert_eq!(
        format_branch_preview(
            "> **Bold** *italic* `code` and [Shale](https://example.com)",
            64
        ),
        "Bold italic code and Shale"
    );
    assert_eq!(
        format_branch_preview("- ~~struck~~ ![diagram](img.png)\nsecond line", 64),
        "struck diagram second line"
    );
    assert_eq!(
        format_branch_preview("### Heading with a very long title", 12),
        "Heading with…"
    );
}

#[test]
fn model_picker_groups_by_provider_and_prioritizes_configured_and_local_online() {
    let mut state = ShaleUiState::default();
    let anthropic_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::Anthropic)
        .map(|p| p.id)
        .expect("Anthropic provider");
    let ollama_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::Ollama)
        .map(|p| p.id)
        .expect("Ollama provider");

    let providers = state.providers.clone();
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: vec![ProviderKind::Anthropic],
        configured_provider_ids: vec![anthropic_id],
    });
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: vec![DiscoveredRuntimeSummary {
            preset_id: "ollama".into(),
            display_name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: "http://127.0.0.1:11434".into(),
            online: true,
            models: vec![sample_model("llama3.3:70b", ProviderKind::Ollama)],
            detected_server: Some("Ollama".into()),
        }],
    });

    let options = state.model_picker_options();
    assert!(!options.is_empty());

    // Configured / online-local options must appear before unconfigured / offline ones.
    let first_unready = options
        .iter()
        .position(|o| !o.is_configured)
        .expect("unconfigured models present");
    assert!(
        options[..first_unready].iter().all(|o| o.is_configured),
        "configured/online models must precede unconfigured models"
    );
    assert!(
        options[first_unready..].iter().all(|o| !o.is_configured),
        "all unconfigured models must stay grouped after ready ones"
    );

    // Provider groups must be strictly contiguous (no provider header repeated).
    let mut seen_groups: HashSet<(Option<ProviderId>, ProviderKind, String)> = HashSet::new();
    let mut prev_group: Option<(Option<ProviderId>, ProviderKind, String)> = None;
    for opt in &options {
        let group = (opt.provider_id, opt.provider, opt.provider_label.clone());
        if prev_group.as_ref() != Some(&group) {
            assert!(
                seen_groups.insert(group.clone()),
                "provider group {group:?} was split across multiple sections"
            );
            prev_group = Some(group);
        }
    }

    // Verify readiness status labels.
    let anthropic_opt = options
        .iter()
        .find(|o| o.provider_id == Some(anthropic_id))
        .expect("Anthropic model");
    assert_eq!(anthropic_opt.status_label, "Configured");
    let ollama_opt = options
        .iter()
        .find(|o| o.provider_id == Some(ollama_id))
        .expect("Ollama model");
    assert_eq!(ollama_opt.status_label, "Local · Online");
    let openai_opt = options
        .iter()
        .find(|o| o.provider == ProviderKind::OpenAi)
        .expect("OpenAI model");
    assert_eq!(openai_opt.status_label, "No key");

    // Filtering matches provider, model ID, and status tokens.
    let ollama_filtered = state.filtered_model_picker_options("local online");
    assert!(!ollama_filtered.is_empty());
    assert!(
        ollama_filtered
            .iter()
            .all(|o| o.provider == ProviderKind::Ollama && o.is_configured)
    );
}

#[test]
fn arena_default_targets_use_configured_and_local_providers_not_four_hardcoded() {
    let mut state = ShaleUiState::default();
    // Fresh unconfigured install: 2 default catalog slots, not 4 hardcoded providers.
    assert_eq!(state.arena_slots.len(), MIN_ARENA_COLUMNS);

    // Configure only Anthropic + online local Ollama.
    let anthropic_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::Anthropic)
        .map(|p| p.id)
        .expect("Anthropic provider");
    let providers = state.providers.clone();
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: vec![ProviderKind::Anthropic],
        configured_provider_ids: vec![anthropic_id],
    });
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: vec![DiscoveredRuntimeSummary {
            preset_id: "ollama".into(),
            display_name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: "http://127.0.0.1:11434".into(),
            online: true,
            models: vec![sample_model("qwen2.5-coder:32b", ProviderKind::Ollama)],
            detected_server: Some("Ollama".into()),
        }],
    });

    let targets = state.resolved_arena_targets();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].provider_kind, ProviderKind::Anthropic);
    assert_eq!(targets[1].provider_kind, ProviderKind::Ollama);
    assert_eq!(targets[1].model_id, "qwen2.5-coder:32b");

    // With only 1 configured cloud provider (no online local runtimes), both default slots
    // come from that configured provider rather than targeting unconfigured providers.
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: Vec::new(),
    });
    let single_provider_targets = state.resolved_arena_targets();
    assert_eq!(single_provider_targets.len(), MIN_ARENA_COLUMNS);
    assert!(
        single_provider_targets
            .iter()
            .all(|t| t.provider_kind == ProviderKind::Anthropic),
        "expected all default Arena targets to use configured Anthropic, got {single_provider_targets:?}"
    );
}

#[test]
fn arena_slot_add_remove_and_model_selection_enforce_bounds() {
    let mut state = ShaleUiState::default();
    let anthropic_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::Anthropic)
        .map(|p| p.id)
        .expect("Anthropic provider");
    let google_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::Google)
        .map(|p| p.id)
        .expect("Google provider");
    let providers = state.providers.clone();
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: vec![ProviderKind::Anthropic, ProviderKind::Google],
        configured_provider_ids: vec![anthropic_id, google_id],
    });

    assert_eq!(state.arena_slots.len(), 2);
    // Cannot remove below MIN_ARENA_COLUMNS (2).
    assert!(!state.remove_arena_slot(0));
    assert_eq!(state.arena_slots.len(), 2);

    // Add up to MAX_ARENA_COLUMNS (4); added models should come from configured providers,
    // not hardcoded `o4-mini`.
    assert!(state.add_arena_slot());
    assert_eq!(state.arena_slots.len(), 3);
    assert_ne!(state.arena_slots[2].model_id, "o4-mini");
    assert!(matches!(
        state.arena_slots[2].provider_kind,
        ProviderKind::Anthropic | ProviderKind::Google
    ));

    assert!(state.add_arena_slot());
    assert_eq!(state.arena_slots.len(), MAX_ARENA_COLUMNS);
    // Cannot exceed MAX_ARENA_COLUMNS.
    assert!(!state.add_arena_slot());
    assert_eq!(state.arena_slots.len(), MAX_ARENA_COLUMNS);

    // Selecting a model for slot 1 updates arena_slots and resolved_arena_targets.
    assert!(state.set_arena_slot_model(1, Some(google_id), ProviderKind::Google, "gemini-2.5-pro"));
    let targets = state.resolved_arena_targets();
    assert_eq!(targets[1].provider_kind, ProviderKind::Google);
    assert_eq!(targets[1].model_id, "gemini-2.5-pro");

    // Removing a column shrinks back down to 2, then stops at MIN_ARENA_COLUMNS.
    assert!(state.remove_arena_slot(3));
    assert!(state.remove_arena_slot(2));
    assert_eq!(state.arena_slots.len(), MIN_ARENA_COLUMNS);
    assert!(!state.remove_arena_slot(1));
}

#[test]
fn model_picker_and_arena_defaults_treat_online_openai_compatible_runtime_as_ready() {
    let mut state = ShaleUiState::default();
    // Default blank OpenAI-Compatible config exists (empty base_url, no key).
    let blank_compat_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::OpenAiCompatible && p.base_url.trim().is_empty())
        .map(|p| p.id)
        .expect("default blank OpenAI-Compatible provider");
    let anthropic_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::Anthropic)
        .map(|p| p.id)
        .expect("Anthropic provider");

    let providers = state.providers.clone();
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: vec![ProviderKind::Anthropic],
        configured_provider_ids: vec![anthropic_id],
    });
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: vec![DiscoveredRuntimeSummary {
            preset_id: "vllm".into(),
            display_name: "vLLM".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:8000/v1".into(),
            online: true,
            models: vec![sample_model(
                "meta-llama/Llama-3.3-70B-Instruct",
                ProviderKind::OpenAiCompatible,
            )],
            detected_server: Some("vLLM".into()),
        }],
    });

    let options = state.model_picker_options();
    let vllm_opt = options
        .iter()
        .find(|o| o.model_id == "meta-llama/Llama-3.3-70B-Instruct")
        .expect("vLLM model must appear in model picker options");
    // Must NOT match the blank default OpenAI-Compatible config or be labeled "No key".
    assert_ne!(vllm_opt.provider_id, Some(blank_compat_id));
    assert_eq!(vllm_opt.provider_id, None);
    assert_eq!(vllm_opt.provider_label, "vLLM");
    assert!(vllm_opt.is_configured);
    assert_eq!(vllm_opt.status_label, "Local · Online");

    // Must be sorted in the ready section before unconfigured cloud providers.
    let vllm_pos = options
        .iter()
        .position(|o| o.model_id == "meta-llama/Llama-3.3-70B-Instruct")
        .expect("vLLM position");
    let first_unready = options
        .iter()
        .position(|o| !o.is_configured)
        .expect("unconfigured models present");
    assert!(
        vllm_pos < first_unready,
        "online vLLM runtime must sort in ready section before unconfigured providers"
    );

    // Must be included in default_arena_targets() alongside configured Anthropic.
    let targets = state.default_arena_targets();
    assert_eq!(targets.len(), 2);
    assert!(
        targets.iter().any(|t| {
            t.provider_kind == ProviderKind::OpenAiCompatible
                && t.model_id == "meta-llama/Llama-3.3-70B-Instruct"
        }),
        "online vLLM runtime should be included in default_arena_targets(), got {targets:?}"
    );

    // When a matching OpenAiCompatible provider config with normalized base_url exists,
    // the discovered runtime binds to that provider's ID and label.
    let mut vllm_cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    vllm_cfg.display_name = "My Local vLLM".into();
    vllm_cfg.base_url = "http://127.0.0.1:8000/v1/".into();
    vllm_cfg.enabled = true;
    let vllm_cfg_id = vllm_cfg.id;
    let mut updated_providers = state.providers.clone();
    updated_providers.push(vllm_cfg);
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers: updated_providers,
        configured_keys: vec![ProviderKind::Anthropic],
        configured_provider_ids: vec![anthropic_id],
    });
    let options_matched = state.model_picker_options();
    let matched_opt = options_matched
        .iter()
        .find(|o| o.model_id == "meta-llama/Llama-3.3-70B-Instruct")
        .expect("matched vLLM option");
    assert_eq!(matched_opt.provider_id, Some(vllm_cfg_id));
    assert_eq!(matched_opt.provider_label, "My Local vLLM");
    assert!(matched_opt.is_configured);
    assert_eq!(matched_opt.status_label, "Local · Online");
}

#[test]
fn arena_slot_mutations_are_blocked_while_streaming_and_reset_completed_session_cleanly() {
    let mut state = ShaleUiState::default();
    let columns = vec![
        ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            ModelParams::default(),
        ),
        ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
        ArenaColumn::new(
            ProviderKind::Google,
            "gemini-2.5-pro",
            ModelParams::default(),
        ),
    ];
    let mut session =
        ArenaSession::new("Compare Rust vs Go", columns).expect("valid arena session");
    session.columns[0].status = MessageStatus::Streaming;
    session.columns[1].status = MessageStatus::Streaming;
    session.columns[2].status = MessageStatus::Pending;
    let session_id = session.id;
    let _ = state.apply_core_event(CoreEvent::ArenaStarted {
        session: Box::new(session),
    });
    assert!(state.is_arena_streaming());

    // While streaming, removing, adding, or changing column models must be rejected so
    // backend ArenaDelta / ArenaColumnFinished column indices never shift.
    assert!(!state.remove_arena_slot(0));
    assert!(!state.add_arena_slot());
    assert!(!state.set_arena_slot_model(
        1,
        None,
        ProviderKind::Anthropic,
        "claude-opus-4-20250514"
    ));
    assert_eq!(
        state.arena_session.as_ref().unwrap().columns.len(),
        3,
        "streaming session column count must remain unchanged"
    );

    // Backend deltas for indices 0, 1, 2 still land on the original columns.
    let _ = state.apply_core_event(CoreEvent::ArenaDelta {
        session_id,
        column_index: 0,
        text_delta: "Anthropic delta".into(),
        reasoning_delta: None,
    });
    let _ = state.apply_core_event(CoreEvent::ArenaDelta {
        session_id,
        column_index: 1,
        text_delta: "OpenAI delta".into(),
        reasoning_delta: None,
    });
    let _ = state.apply_core_event(CoreEvent::ArenaDelta {
        session_id,
        column_index: 2,
        text_delta: "Google delta".into(),
        reasoning_delta: None,
    });
    for idx in 0..3 {
        let _ = state.apply_core_event(CoreEvent::ArenaColumnFinished {
            session_id,
            column_index: idx,
            status: MessageStatus::Complete,
            usage: None,
            latency: None,
            cost_usd: None,
        });
    }
    assert!(!state.is_arena_streaming());
    let sess = state.arena_session.as_ref().expect("completed session");
    assert_eq!(sess.columns[0].content, "Anthropic delta");
    assert_eq!(sess.columns[1].content, "OpenAI delta");
    assert_eq!(sess.columns[2].content, "Google delta");

    // Once completed, removing column 0 clears arena_session (so PickArenaWinner can never
    // fire with shifted indices against the old backend session) while preserving the
    // remaining 2 slots [OpenAI, Google] ready for the next Run.
    assert!(state.remove_arena_slot(0));
    assert!(
        state.arena_session.is_none(),
        "removing a column from a completed session must reset arena_session"
    );
    let remaining = state.resolved_arena_targets();
    assert_eq!(remaining.len(), 2);
    assert_eq!(remaining[0].model_id, "gpt-4.1");
    assert_eq!(remaining[1].model_id, "gemini-2.5-pro");
}

#[test]
fn first_pending_tool_call_and_active_gate_respect_branch_mode_and_overlays() {
    let mut state = ShaleUiState::default();
    assert_eq!(state.first_pending_tool_call(), None);
    assert!(!state.has_active_pending_approval());

    let conv = Conversation::new("Approval test");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let root_user = Message::user(conv_id, None, "Run tools");
    let root_id = root_user.id;
    tree.insert_message(root_user).expect("insert root");

    let mut approved_tc = ToolCallRecord::pending("shell", "ls", json!({}));
    approved_tc.approval = shale_core::ToolApprovalState::Approved;
    let pending_tc1 = ToolCallRecord::pending("shell", "cat", json!({"path": "a.txt"}));
    let pending_tc1_id = pending_tc1.id;
    let pending_tc2 = ToolCallRecord::pending("shell", "cat", json!({"path": "b.txt"}));
    let mut branch_a = Message::assistant(
        conv_id,
        Some(root_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Branch A",
        MessageStatus::Complete,
    );
    let branch_a_id = branch_a.id;
    branch_a.tool_calls = vec![approved_tc, pending_tc1, pending_tc2];
    tree.insert_message(branch_a).expect("insert branch A");

    // Second sibling branch with NO pending tool calls becomes active upon insert.
    let branch_b = Message::assistant(
        conv_id,
        Some(root_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Branch B",
        MessageStatus::Complete,
    );
    tree.insert_message(branch_b).expect("insert branch B");
    state.active_tree = Some(tree);

    // Inactive branch's pending calls must NOT be reported.
    assert_eq!(state.first_pending_tool_call(), None);
    assert!(!state.has_active_pending_approval());

    // Switch back to Branch A: first pending call (skipping approved) is reported.
    state
        .active_tree
        .as_mut()
        .expect("tree")
        .switch_to_branch(branch_a_id)
        .expect("switch to branch A");
    assert_eq!(
        state.first_pending_tool_call(),
        Some((conv_id, branch_a_id, pending_tc1_id))
    );
    assert!(state.has_active_pending_approval());

    // Non-Chat modes disable the active pending approval shortcut context.
    for mode in [AppMode::Arena, AppMode::Settings] {
        state.mode = mode;
        assert!(!state.has_active_pending_approval());
    }
    state.mode = AppMode::Chat;
    assert!(state.has_active_pending_approval());

    // Modal overlays and standalone/overlay Quick Ask also disable it.
    state.quick_ask_open = true;
    assert!(!state.has_active_pending_approval());
    state.quick_ask_open = false;

    state.model_picker_target = Some(ModelPickerTarget::ActiveChat);
    assert!(!state.has_active_pending_approval());
    state.model_picker_target = None;

    state.command_palette_open = true;
    assert!(!state.has_active_pending_approval());
    state.command_palette_open = false;

    state.global_search_open = true;
    assert!(!state.has_active_pending_approval());
    state.global_search_open = false;

    state.keyboard_cheatsheet_open = true;
    assert!(!state.has_active_pending_approval());
    state.keyboard_cheatsheet_open = false;

    state.standalone_quick_ask = true;
    assert!(!state.has_active_pending_approval());
    state.standalone_quick_ask = false;
    assert!(state.has_active_pending_approval());
}

#[test]
fn active_path_cache_precomputes_siblings_and_invalidates_on_updates() {
    let mut state = ShaleUiState::default();
    let conv = Conversation::new("Branching cache test");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let u1_id = tree
        .insert_message(Message::user(conv_id, None, "Prompt 1"))
        .expect("insert u1");
    let a1_id = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Answer v1",
            MessageStatus::Complete,
        ))
        .expect("insert a1");
    let a2_id = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Answer v2",
            MessageStatus::Complete,
        ))
        .expect("insert a2");
    let a3_id = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Answer v3",
            MessageStatus::Complete,
        ))
        .expect("insert a3");
    tree.switch_to_branch(a2_id).expect("select middle sibling");

    let effect = state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    assert_eq!(effect.reset_scroller, Some(2));
    let rebuilds_after_load = state.active_path_cache_rebuilds();
    assert_eq!(rebuilds_after_load, 1);

    // Repeated reads must hit the cache with zero additional rebuilds.
    assert_eq!(state.active_message_count(), 2);
    assert_eq!(state.first_branched_row(), Some(1));
    assert_eq!(state.active_row_index(u1_id), Some(0));
    assert_eq!(state.active_row_index(a2_id), Some(1));
    assert_eq!(state.active_row_index(a1_id), None);
    assert_eq!(
        state.active_path_node(0),
        Some(ActivePathNode {
            message_id: u1_id,
            sibling_index: 0,
            sibling_count: 1,
            prev_sibling_id: None,
            next_sibling_id: None,
        })
    );
    assert_eq!(
        state.active_path_node(1),
        Some(ActivePathNode {
            message_id: a2_id,
            sibling_index: 1,
            sibling_count: 3,
            prev_sibling_id: Some(a1_id),
            next_sibling_id: Some(a3_id),
        })
    );
    assert_eq!(state.first_pending_tool_call(), None);
    assert!(!state.is_streaming());
    assert_eq!(state.streaming_message_id(), None);
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds_after_load);

    // StreamDelta / StreamFinished update message content in place without rebuilding the path cache.
    let delta_eff = state.apply_core_event(CoreEvent::StreamDelta {
        conversation_id: conv_id,
        message_id: a2_id,
        text_delta: " + more".into(),
        reasoning_delta: None,
    });
    assert_eq!(delta_eff.remeasure_row, Some(1));
    assert!(state.is_streaming());
    assert_eq!(state.streaming_message_id(), Some(a2_id));
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds_after_load);

    let fin_eff = state.apply_core_event(CoreEvent::StreamFinished {
        conversation_id: conv_id,
        message_id: a2_id,
        usage: None,
        latency: None,
        status: MessageStatus::Complete,
    });
    assert_eq!(fin_eff.remeasure_row, Some(1));
    assert!(!state.is_streaming());
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds_after_load);

    // ToolApprovalRequested invalidates the cache so first_pending_tool_call updates accurately.
    let tc = ToolCallRecord::pending("fs", "read_file", json!({"path": "README.md"}));
    let tc_id = tc.id;
    let approval_eff = state.apply_core_event(CoreEvent::ToolApprovalRequested {
        conversation_id: conv_id,
        message_id: a2_id,
        tool_call: tc.clone(),
    });
    assert_eq!(approval_eff.remeasure_row, Some(1));
    assert_eq!(
        state.first_pending_tool_call(),
        Some((conv_id, a2_id, tc_id))
    );
    assert_eq!(state.first_pending_tool_call_id(), Some(tc_id));

    let mut approved_tc = tc;
    approved_tc.approval = shale_core::ToolApprovalState::Approved;
    state.apply_core_event(CoreEvent::ToolCallUpdated {
        conversation_id: conv_id,
        message_id: a2_id,
        tool_call: approved_tc,
    });
    assert_eq!(state.first_pending_tool_call(), None);

    // MessageAdded rebuilds the cache with the new active leaf.
    let u2 = Message::user(conv_id, Some(a2_id), "Follow-up");
    let u2_id = u2.id;
    let add_eff = state.apply_core_event(CoreEvent::MessageAdded {
        conversation_id: conv_id,
        message: Box::new(u2),
    });
    assert_eq!(add_eff.reset_scroller, Some(3));
    assert_eq!(state.active_message_count(), 3);
    assert_eq!(state.active_row_index(u2_id), Some(2));

    // Direct tree branch switch is detected automatically on next read.
    let rebuilds_before_switch = state.active_path_cache_rebuilds();
    state
        .active_tree
        .as_mut()
        .expect("active_tree")
        .switch_to_branch(a1_id)
        .expect("switch to a1");
    assert_eq!(state.active_message_count(), 2);
    assert_eq!(
        state.active_path_node(1),
        Some(ActivePathNode {
            message_id: a1_id,
            sibling_index: 0,
            sibling_count: 3,
            prev_sibling_id: None,
            next_sibling_id: Some(a2_id),
        })
    );
    assert_eq!(
        state.active_path_cache_rebuilds(),
        rebuilds_before_switch + 1
    );

    // ConversationDeleted clears the tree and invalidates the cache.
    let del_eff = state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: conv_id,
    });
    assert_eq!(del_eff.reset_scroller, Some(0));
    assert_eq!(state.active_message_count(), 0);
    assert_eq!(state.first_branched_row(), None);
}

#[test]
fn conversation_summary_updated_upserts_and_preserves_sidebar_sort_order() {
    let mut state = ShaleUiState::default();
    let now = Utc::now();

    let id_old = ConversationId::new();
    let id_mid = ConversationId::new();
    let id_new = ConversationId::new();

    // Insert out of order via incremental ConversationSummaryUpdated events.
    state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: ConversationSummary {
            id: id_old,
            title: "Older".into(),
            folder_id: None,
            pinned: false,
            preset_id: None,
            created_at: now - Duration::minutes(30),
            updated_at: now - Duration::minutes(30),
            message_count: 1,
            preview: Some("old preview".into()),
        },
    });
    state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: ConversationSummary {
            id: id_new,
            title: "Newest".into(),
            folder_id: None,
            pinned: false,
            preset_id: None,
            created_at: now - Duration::minutes(5),
            updated_at: now - Duration::minutes(5),
            message_count: 2,
            preview: Some("new preview".into()),
        },
    });
    state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: ConversationSummary {
            id: id_mid,
            title: "Middle".into(),
            folder_id: None,
            pinned: false,
            preset_id: None,
            created_at: now - Duration::minutes(15),
            updated_at: now - Duration::minutes(15),
            message_count: 3,
            preview: Some("mid preview".into()),
        },
    });

    let ids: Vec<ConversationId> = state.conversations.iter().map(|c| c.id).collect();
    assert_eq!(ids, vec![id_new, id_mid, id_old]);

    // Pinning the oldest conversation moves it to index 0 and updates preview/count.
    state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: ConversationSummary {
            id: id_old,
            title: "Older (Pinned)".into(),
            folder_id: None,
            pinned: true,
            preset_id: None,
            created_at: now - Duration::minutes(30),
            updated_at: now - Duration::minutes(30),
            message_count: 4,
            preview: Some("updated pinned preview".into()),
        },
    });
    assert_eq!(state.conversations.len(), 3);
    assert_eq!(state.conversations[0].id, id_old);
    assert_eq!(state.conversations[0].title, "Older (Pinned)");
    assert_eq!(state.conversations[0].message_count, 4);
    assert_eq!(
        state.conversations[0].preview.as_deref(),
        Some("updated pinned preview")
    );

    // ConversationDeleted removes it cleanly without needing ConversationsLoaded.
    state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: id_mid,
    });
    let remaining: Vec<ConversationId> = state.conversations.iter().map(|c| c.id).collect();
    assert_eq!(remaining, vec![id_old, id_new]);
}

#[test]
fn arena_text_cache_reuses_arc_buffers_across_reads_and_single_column_deltas() {
    let mut state = ShaleUiState::default();
    let cols = vec![
        ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
        ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            ModelParams::default(),
        ),
        ArenaColumn::new(
            ProviderKind::Google,
            "gemini-2.5-pro",
            ModelParams::default(),
        ),
        ArenaColumn::new(ProviderKind::Ollama, "llama3.3", ModelParams::default()),
    ];
    let session = ArenaSession::new("Compare sorting algorithms", cols).expect("valid arena");
    let session_id = session.id;
    state.apply_core_event(CoreEvent::ArenaStarted {
        session: Box::new(session),
    });

    let prompt_a = state.arena_prompt_shared().expect("prompt cached");
    let col_a: Vec<Arc<str>> = (0..4)
        .map(|i| state.arena_column_content_shared(i).expect("col cached"))
        .collect();
    let model_a: Vec<Arc<str>> = (0..4)
        .map(|i| state.arena_column_model_id_shared(i).expect("model cached"))
        .collect();

    assert_eq!(state.arena_prompt_cache_allocations(), 1);
    assert_eq!(state.arena_content_cache_allocations(), 4);

    // Second read with no mutations reuses exact same Arc<str> allocations.
    let prompt_b = state.arena_prompt_shared().expect("prompt reused");
    assert!(Arc::ptr_eq(&prompt_a, &prompt_b));
    for (i, prev) in col_a.iter().enumerate() {
        let next = state.arena_column_content_shared(i).expect("col reused");
        assert!(Arc::ptr_eq(prev, &next), "column {i} must reuse Arc<str>");
    }
    assert_eq!(state.arena_prompt_cache_allocations(), 1);
    assert_eq!(state.arena_content_cache_allocations(), 4);

    // Delta on column 1 only allocates a new buffer for column 1; columns 0, 2, 3 & prompt reuse Arcs.
    state.apply_core_event(CoreEvent::ArenaDelta {
        session_id,
        column_index: 1,
        text_delta: "Merge sort is O(n log n).".into(),
        reasoning_delta: None,
    });

    let prompt_c = state.arena_prompt_shared().expect("prompt still reused");
    assert!(Arc::ptr_eq(&prompt_a, &prompt_c));
    assert_eq!(state.arena_prompt_cache_allocations(), 1);

    let col1_updated = state.arena_column_content_shared(1).expect("col 1 updated");
    assert_eq!(col1_updated.as_ref(), "Merge sort is O(n log n).");
    assert!(!Arc::ptr_eq(&col_a[1], &col1_updated));
    assert_eq!(state.arena_content_cache_allocations(), 5);

    for i in [0, 2, 3] {
        let unchanged = state
            .arena_column_content_shared(i)
            .expect("unchanged col reused");
        assert!(
            Arc::ptr_eq(&col_a[i], &unchanged),
            "unrelated column {i} must not reallocate on column 1 delta"
        );
    }
    assert_eq!(state.arena_content_cache_allocations(), 5);

    // Reasoning-only delta (empty text_delta) must not reallocate column content.
    state.apply_core_event(CoreEvent::ArenaDelta {
        session_id,
        column_index: 1,
        text_delta: String::new(),
        reasoning_delta: Some("thinking...".into()),
    });
    let col1_same = state
        .arena_column_content_shared(1)
        .expect("col 1 unchanged");
    assert!(Arc::ptr_eq(&col1_updated, &col1_same));
    assert_eq!(state.arena_content_cache_allocations(), 5);

    // Finishing columns & picking winner must not reallocate any column text.
    for i in 0..4 {
        state.apply_core_event(CoreEvent::ArenaColumnFinished {
            session_id,
            column_index: i,
            usage: None,
            latency: None,
            cost_usd: None,
            status: MessageStatus::Complete,
        });
    }
    state.apply_core_event(CoreEvent::ArenaWinnerPicked {
        session_id,
        column_index: 1,
    });
    assert!(Arc::ptr_eq(
        &col1_updated,
        &state.arena_column_content_shared(1).expect("col 1")
    ));
    assert_eq!(state.arena_content_cache_allocations(), 5);

    // Changing column 2 model refreshes only column 2's cached model_id.
    assert!(state.set_arena_slot_model(2, None, ProviderKind::OpenAi, "o3-mini"));
    assert_eq!(
        state
            .arena_column_model_id_shared(2)
            .expect("updated model")
            .as_ref(),
        "o3-mini"
    );
    assert!(Arc::ptr_eq(
        &model_a[0],
        &state.arena_column_model_id_shared(0).expect("col 0 model")
    ));

    // Starting a new ArenaSession resets the cache cleanly.
    let next_session = ArenaSession::new(
        "Second prompt",
        vec![
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
            ArenaColumn::new(
                ProviderKind::Google,
                "gemini-2.5-pro",
                ModelParams::default(),
            ),
        ],
    )
    .expect("valid second arena");
    state.apply_core_event(CoreEvent::ArenaStarted {
        session: Box::new(next_session),
    });
    assert_eq!(
        state.arena_prompt_shared().expect("new prompt").as_ref(),
        "Second prompt"
    );
    assert_eq!(state.arena_prompt_cache_allocations(), 2);
}

#[test]
fn sidebar_cache_memoizes_grouping_across_stream_deltas_and_invalidates_on_updates() {
    let mut state = ShaleUiState::default();
    let now = Utc::now();
    let folder = Folder::new("Projects", 0);
    let folder_id = folder.id;

    let mut convs = Vec::with_capacity(500);
    for i in 0..500usize {
        let (pinned, fid, updated_at) = match i {
            0 => (true, None, now - Duration::minutes(1)),
            1 => (false, Some(folder_id), now - Duration::minutes(2)),
            2 => (false, None, now - Duration::hours(30)),
            3 => (false, None, now - Duration::days(5)),
            _ => (false, None, now - Duration::minutes(10 + i as i64)),
        };
        convs.push(ConversationSummary {
            id: ConversationId::new(),
            title: format!("Conversation {i:04}"),
            folder_id: fid,
            pinned,
            preset_id: None,
            created_at: updated_at,
            updated_at,
            message_count: 2,
            preview: None,
        });
    }

    let active_conv = Conversation::new("Active");
    let active_conv_id = active_conv.id;
    let mut tree = ConversationTree::new(active_conv);
    let u1 = Message::user(active_conv_id, None, "Hello");
    let u1_id = u1.id;
    tree.insert_message(u1).expect("insert user");
    let a1 = Message::assistant(
        active_conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        DEFAULT_MODEL_ID,
        "",
        MessageStatus::Streaming,
    );
    let a1_id = a1.id;
    tree.insert_message(a1).expect("insert assistant");

    state.apply_core_event(CoreEvent::ConversationsLoaded {
        conversations: convs,
        folders: vec![folder],
    });
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });

    let rows = state.sidebar_display_rows();
    let rebuilds_after_load = state.sidebar_cache_rebuilds();
    assert_eq!(rebuilds_after_load, 1);
    assert!(
        rows.iter()
            .any(|r| matches!(r, SidebarDisplayRow::SectionHeader("PINNED")))
    );
    assert!(
        rows.iter()
            .any(|r| matches!(r, SidebarDisplayRow::FoldersHeader))
    );
    assert!(
        rows.iter()
            .any(|r| matches!(r, SidebarDisplayRow::SectionHeader("TODAY")))
    );
    assert!(
        rows.iter()
            .any(|r| matches!(r, SidebarDisplayRow::SectionHeader("YESTERDAY")))
    );
    assert!(
        rows.iter()
            .any(|r| matches!(r, SidebarDisplayRow::SectionHeader("EARLIER")))
    );
    assert_eq!(state.visible_sidebar_conversation_ids().len(), 500);
    assert_eq!(state.sidebar_cache_rebuilds(), rebuilds_after_load);

    // 50 streaming token deltas must never rebuild the grouped sidebar cache.
    for i in 0..50 {
        state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id: active_conv_id,
            message_id: a1_id,
            text_delta: format!("tok{i} "),
            reasoning_delta: None,
        });
        let _ = state.sidebar_display_rows();
        let _ = state.visible_sidebar_conversation_ids();
    }
    assert_eq!(
        state.sidebar_cache_rebuilds(),
        rebuilds_after_load,
        "StreamDelta must not recompute grouped sidebar rows"
    );

    // Collapsing a folder invalidates the cache and hides foldered threads.
    state.collapsed_folders.insert(folder_id);
    state.bump_sidebar_generation();
    assert_eq!(state.visible_sidebar_conversation_ids().len(), 499);
    assert_eq!(state.sidebar_cache_rebuilds(), rebuilds_after_load + 1);

    // Filtering via sidebar_search_query rebuilds once and narrows results.
    state.sidebar_search_query = "0499".into();
    state.bump_sidebar_generation();
    let filtered = state.visible_sidebar_conversation_ids();
    assert_eq!(filtered.len(), 1);
    assert_eq!(state.sidebar_cache_rebuilds(), rebuilds_after_load + 2);
}

#[test]
fn branch_map_cache_and_usage_skip_rebuilds_on_stream_deltas() {
    let mut state = ShaleUiState::default();
    let conv = Conversation::new("Branched");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let u1 = Message::user(conv_id, None, "Compare schedulers");
    let u1_id = u1.id;
    tree.insert_message(u1).expect("insert user");

    let a1 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        DEFAULT_MODEL_ID,
        "First branch",
        MessageStatus::Complete,
    );
    tree.insert_message(a1).expect("insert branch 1");

    let a2 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        DEFAULT_MODEL_ID,
        "",
        MessageStatus::Streaming,
    );
    let a2_id = a2.id;
    tree.insert_message(a2).expect("insert branch 2");

    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });

    let (nodes, forks) = state.cached_branch_map(40);
    assert_eq!(nodes.len(), 3);
    assert_eq!(forks, 1);
    let branch_rebuilds = state.branch_map_cache_rebuilds();
    let path_rebuilds = state.active_path_cache_rebuilds();
    assert_eq!(branch_rebuilds, 1);

    // 50 streaming deltas must NOT rebuild branch map or active path caches.
    for i in 0..50 {
        state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: a2_id,
            text_delta: format!("word{i} "),
            reasoning_delta: None,
        });
        let _ = state.cached_branch_map(40);
        let _ = state.active_path_usage_and_cost();
    }
    assert_eq!(
        state.branch_map_cache_rebuilds(),
        branch_rebuilds,
        "StreamDelta must not recompute inspector branch map"
    );
    assert_eq!(
        state.active_path_cache_rebuilds(),
        path_rebuilds,
        "StreamDelta must not rebuild active path cache"
    );

    // StreamFinished updates cached usage/cost and refreshes branch map once.
    state.apply_core_event(CoreEvent::StreamFinished {
        conversation_id: conv_id,
        message_id: a2_id,
        usage: Some(TokenUsage {
            input_tokens: 1_000,
            output_tokens: 250,
            cached_tokens: 200,
            reasoning_tokens: 0,
            ..TokenUsage::default()
        }),
        latency: None,
        status: MessageStatus::Complete,
    });
    let (usage, cost) = state.active_path_usage_and_cost();
    assert_eq!(usage.input_tokens, 1_000);
    assert_eq!(usage.output_tokens, 250);
    assert!(cost > 0.0);

    let (nodes_after, forks_after) = state.cached_branch_map(40);
    assert_eq!(nodes_after.len(), 3);
    assert_eq!(forks_after, 1);
    assert_eq!(state.branch_map_cache_rebuilds(), branch_rebuilds + 1);
    assert!(
        nodes_after
            .iter()
            .any(|n| n.message_id == a2_id && n.preview.starts_with("word0"))
    );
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
fn global_shortcut_validator_detects_conflicts_and_reserved_keys() {
    assert_eq!(
        validate_global_shortcut_input("Alt+Space"),
        Ok("Alt+Space".to_owned())
    );
    assert_eq!(
        validate_global_shortcut_input("CmdOrCtrl+Shift+Space"),
        Ok("CmdOrCtrl+Shift+Space".to_owned())
    );
    assert_eq!(
        validate_global_shortcut_input("ctrl-alt-q"),
        Ok("Ctrl+Alt+Q".to_owned())
    );

    // Missing modifier rejected.
    assert!(validate_global_shortcut_input("Space").is_err());
    assert!(validate_global_shortcut_input("Shift+A").is_err());

    // OS-reserved shortcuts rejected.
    let cad_err = validate_global_shortcut_input("Ctrl+Alt+Delete").unwrap_err();
    assert!(cad_err.contains("reserved"));
    let alt_f4_err = validate_global_shortcut_input("Alt+F4").unwrap_err();
    assert!(alt_f4_err.contains("reserved"));

    // Built-in Shale shortcuts rejected with specific conflict label.
    let palette_err = validate_global_shortcut_input("CmdOrCtrl+K").unwrap_err();
    assert!(palette_err.contains("Command Palette"));
    let arena_err = validate_global_shortcut_input("CmdOrCtrl+Shift+A").unwrap_err();
    assert!(arena_err.contains("Multi-Model Arena"));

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
    let prefs = state.to_preferences();
    assert_eq!(prefs.global_quick_ask_shortcut, "Alt+Space");
    assert!(prefs.keep_in_tray);

    let mut restored = ShaleUiState::default();
    restored.apply_core_event(CoreEvent::PreferencesLoaded { preferences: prefs });
    assert_eq!(restored.global_quick_ask_shortcut, "Alt+Space");
    assert!(restored.keep_in_tray);
}

#[test]
fn artifact_pane_state_resets_on_conversation_switch_delete_and_branch_switch() {
    let mut state = ShaleUiState::default();

    // Conversation A with two revisions of `app.rs` on branch 1 and a single-revision
    // sibling branch 2 (where `can_diff == false`).
    let conv_a = Conversation::new("Conv A");
    let conv_a_id = conv_a.id;
    let mut tree_a = ConversationTree::new(conv_a.clone());
    let u1_id = tree_a
        .insert_message(Message::user(conv_a_id, None, "write app.rs"))
        .unwrap();
    let a1_id = tree_a
        .insert_message(Message::assistant(
            conv_a_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "```rust:app.rs\nfn main() {\n    println!(\"v1\");\n}\n```",
            MessageStatus::Complete,
        ))
        .unwrap();
    let a2_id = tree_a
        .insert_message(Message::assistant(
            conv_a_id,
            Some(a1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "```rust:app.rs\nfn main() {\n    println!(\"v2\");\n}\n```",
            MessageStatus::Complete,
        ))
        .unwrap();
    // Sibling branch off u1 with only a single plain-text code block (no diff, no preview).
    let a_alt_id = tree_a
        .insert_message(Message::assistant(
            conv_a_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "```rust:other.rs\nfn alt() {}\n```",
            MessageStatus::Complete,
        ))
        .unwrap();
    tree_a.conversation_mut().active_leaf = Some(a2_id);

    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a),
    });

    // Populate artifact pane with ad-hoc block, selection, hunk, and SplitDiff view mode.
    let ad_hoc =
        shale_core::ArtifactHistory::from_ad_hoc(a2_id, 0, Some("rust"), "let x = 1;", true);
    state.artifact_pane.open = true;
    state.artifact_pane.ad_hoc_artifact = Some(ad_hoc);
    state.artifact_pane.selected_artifact_id = Some("file:app.rs".to_owned());
    state.artifact_pane.selected_version_idx = 1;
    state.artifact_pane.view_mode = ArtifactViewMode::SplitDiff;
    state.artifact_pane.active_hunk_idx = 2;
    state.artifact_pane.select_line(3, false);

    // 1. Branch switch within Conv A to `a_alt` clears ad_hoc, line selection, hunk,
    // missing selected_artifact_id, and clamps SplitDiff -> Code since `other.rs` has only v1.
    let mut updated_conv_a = conv_a;
    updated_conv_a.active_leaf = Some(a_alt_id);
    state.apply_core_event(CoreEvent::ConversationUpdated {
        conversation: updated_conv_a,
    });
    assert!(state.artifact_pane.ad_hoc_artifact.is_none());
    assert!(state.artifact_pane.selected_artifact_id.is_none());
    assert_eq!(state.artifact_pane.selected_version_idx, 0);
    assert_eq!(state.artifact_pane.active_hunk_idx, 0);
    assert!(state.artifact_pane.selected_line_range().is_none());
    assert_eq!(state.artifact_pane.view_mode, ArtifactViewMode::Code);

    // 2. Switching to Conversation B clears ad_hoc_artifact and all selection state.
    state.artifact_pane.ad_hoc_artifact = Some(shale_core::ArtifactHistory::from_ad_hoc(
        a_alt_id,
        0,
        Some("python"),
        "print(1)",
        true,
    ));
    state.artifact_pane.selected_artifact_id = Some("file:other.rs".to_owned());
    state.artifact_pane.selected_version_idx = 3;
    state.artifact_pane.view_mode = ArtifactViewMode::Preview;
    state.artifact_pane.active_hunk_idx = 1;
    state.artifact_pane.select_line(1, false);

    let conv_b = Conversation::new("Conv B");
    let conv_b_id = conv_b.id;
    let tree_b = ConversationTree::new(conv_b);
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_b),
    });
    assert!(state.artifact_pane.ad_hoc_artifact.is_none());
    assert!(state.artifact_pane.selected_artifact_id.is_none());
    assert_eq!(state.artifact_pane.selected_version_idx, 0);
    assert_eq!(state.artifact_pane.active_hunk_idx, 0);
    assert!(state.artifact_pane.selected_line_range().is_none());
    assert_eq!(state.artifact_pane.view_mode, ArtifactViewMode::Code);

    // 3. Deleting the active conversation clears stale ad_hoc_artifact and selection state.
    state.artifact_pane.ad_hoc_artifact = Some(shale_core::ArtifactHistory::from_ad_hoc(
        a_alt_id,
        0,
        Some("python"),
        "print(2)",
        true,
    ));
    state.artifact_pane.selected_artifact_id = Some("stale".to_owned());
    state.artifact_pane.view_mode = ArtifactViewMode::UnifiedDiff;
    state.artifact_pane.select_line(2, false);

    state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: conv_b_id,
    });
    assert!(state.artifact_pane.ad_hoc_artifact.is_none());
    assert!(state.artifact_pane.selected_artifact_id.is_none());
    assert!(state.artifact_pane.selected_line_range().is_none());
    assert_eq!(state.artifact_pane.view_mode, ArtifactViewMode::Code);
}

#[test]
fn artifact_pane_effective_view_mode_clamps_unsupported_modes() {
    assert_eq!(
        ArtifactPaneState::effective_view_mode(ArtifactViewMode::UnifiedDiff, false, false),
        ArtifactViewMode::Code
    );
    assert_eq!(
        ArtifactPaneState::effective_view_mode(ArtifactViewMode::SplitDiff, false, true),
        ArtifactViewMode::Code
    );
    assert_eq!(
        ArtifactPaneState::effective_view_mode(ArtifactViewMode::Preview, true, false),
        ArtifactViewMode::Code
    );
    assert_eq!(
        ArtifactPaneState::effective_view_mode(ArtifactViewMode::SplitDiff, true, false),
        ArtifactViewMode::SplitDiff
    );
    assert_eq!(
        ArtifactPaneState::effective_view_mode(ArtifactViewMode::Preview, false, true),
        ArtifactViewMode::Preview
    );
}

#[test]
fn multi_window_blank_window_does_not_hijack_and_preserves_local_layout() {
    let conv_a = Conversation::new("Window 1 Thread");
    let conv_a_id = conv_a.id;
    let tree_a = ConversationTree::new(conv_a);

    let conv_b = Conversation::new("Window 2 Thread");
    let conv_b_id = conv_b.id;
    let tree_b = ConversationTree::new(conv_b);

    // Blank secondary window: multi_window_scoped = true, accept_initial_conversation = false.
    let mut blank_secondary = ShaleUiState {
        multi_window_scoped: true,
        accept_initial_conversation: false,
        ..ShaleUiState::default()
    };

    // Clicking a conversation in Window 1 emits ConversationLoaded(tree_a);
    // blank Window 2 must NOT hijack it.
    blank_secondary.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a.clone()),
    });
    assert!(
        blank_secondary.active_tree.is_none(),
        "blank secondary window must not hijack ConversationLoaded from another window"
    );

    // Explicit request from Window 2 succeeds.
    blank_secondary.pending_conversation_id = Some(conv_b_id);
    blank_secondary.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_b),
    });
    assert_eq!(blank_secondary.active_conversation_id(), Some(conv_b_id));

    // Primary window accepts the initial bootstrap ConversationLoaded once, then ignores
    // unrequested ConversationLoaded broadcasts from other windows.
    let mut primary = ShaleUiState {
        multi_window_scoped: true,
        accept_initial_conversation: true,
        ..ShaleUiState::default()
    };
    primary.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a),
    });
    assert_eq!(primary.active_conversation_id(), Some(conv_a_id));
    assert!(!primary.accept_initial_conversation);

    // Initial PreferencesLoaded hydrates layout; subsequent broadcast from another window's
    // SyncWindowState must preserve local sidebar/inspector collapse state.
    let initial_prefs = AppPreferences {
        sidebar_collapsed: false,
        inspector_collapsed: false,
        ..Default::default()
    };
    primary.apply_core_event(CoreEvent::PreferencesLoaded {
        preferences: initial_prefs,
    });
    assert!(!primary.sidebar_collapsed);
    assert!(!primary.inspector_collapsed);

    // User collapses sidebar and inspector locally in Window 1.
    primary.sidebar_collapsed = true;
    primary.inspector_collapsed = true;

    let broadcast_prefs = AppPreferences {
        sidebar_collapsed: false,
        inspector_collapsed: false,
        always_visible_focus_rings: true,
        ..Default::default()
    };
    primary.apply_core_event(CoreEvent::PreferencesLoaded {
        preferences: broadcast_prefs,
    });
    assert!(
        primary.sidebar_collapsed,
        "PreferencesLoaded broadcast must not clobber local sidebar_collapsed"
    );
    assert!(
        primary.inspector_collapsed,
        "PreferencesLoaded broadcast must not clobber local inspector_collapsed"
    );
    assert!(
        primary.always_visible_focus_rings,
        "global accessibility preferences must still sync"
    );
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
fn compaction_in_progress_clears_on_failure_delete_and_switch_without_view_hijack() {
    let mut state = ShaleUiState::default();
    let conv_a = Conversation::new("Thread A");
    let conv_a_id = conv_a.id;
    let tree_a = ConversationTree::from_messages(
        conv_a.clone(),
        vec![Message::user(conv_a_id, None, "Hello A")],
    )
    .expect("tree A");
    let conv_b = Conversation::new("Thread B");
    let conv_b_id = conv_b.id;
    let tree_b =
        ConversationTree::from_messages(conv_b, vec![Message::user(conv_b_id, None, "Hello B")])
            .expect("tree B");

    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a),
    });
    state.begin_compaction(conv_a_id);
    assert!(state.compaction_in_progress);

    // Failure event always clears compaction_in_progress.
    state.apply_core_event(CoreEvent::BranchCompactionFailed {
        conversation_id: conv_a_id,
        reason: "store error".into(),
    });
    assert!(!state.compaction_in_progress);
    assert_eq!(state.compacting_conversation_id, None);

    // Switching to Thread B while Thread A is compacting unlocks Thread B, and
    // incremental compaction events for Thread A do not hijack Thread B's view.
    state.begin_compaction(conv_a_id);
    assert!(state.compaction_in_progress);
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_b),
    });
    assert!(!state.compaction_in_progress);
    assert_eq!(state.compacting_conversation_id, Some(conv_a_id));

    let summary_a = Message::system(conv_a_id, None, "Summary of A");
    let summary_a_id = summary_a.id;
    state.apply_core_event(CoreEvent::MessageAdded {
        conversation_id: conv_a_id,
        message: Box::new(summary_a),
    });
    state.apply_core_event(CoreEvent::ConversationUpdated {
        conversation: conv_a,
    });
    state.apply_core_event(CoreEvent::BranchCompacted {
        conversation_id: conv_a_id,
        summary_message_id: summary_a_id,
        compacted_count: 1,
        tokens_before: 100,
        tokens_after: 20,
    });
    assert_eq!(
        state.active_tree.as_ref().map(|t| t.conversation().id),
        Some(conv_b_id),
        "compacting background Thread A must not hijack active Thread B"
    );
    assert!(!state.compaction_in_progress);
    assert_eq!(state.compacting_conversation_id, None);

    // Deleting a compacting conversation clears compaction_in_progress.
    state.begin_compaction(conv_b_id);
    assert!(state.compaction_in_progress);
    state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: conv_b_id,
    });
    assert!(!state.compaction_in_progress);
    assert_eq!(state.compacting_conversation_id, None);
}

#[test]
fn next_turn_context_budget_uses_cached_history_tokens_and_prefers_model_params_system_prompt() {
    let mut state = ShaleUiState::default();
    let conv = Conversation::new("Budget Cache Thread");
    let conv_id = conv.id;
    let u1 = Message::user(conv_id, None, "Explain Rust async cancellation in detail.");
    let a1 = Message::assistant(
        conv_id,
        Some(u1.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "",
        MessageStatus::Streaming,
    );
    let a1_id = a1.id;
    let tree = ConversationTree::from_messages(conv, vec![u1, a1]).expect("tree");

    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    let rebuilds_before = state.active_path_cache_rebuilds();

    let b1 = state.next_turn_context_budget("short draft");
    let b2 = state.next_turn_context_budget("much longer follow-up draft prompt text here");
    assert_eq!(
        state.active_path_cache_rebuilds(),
        rebuilds_before,
        "next_turn_context_budget must read cached history_tokens without rebuilding ActivePathCache"
    );
    assert_eq!(b1.breakdown.history_tokens, b2.breakdown.history_tokens);
    assert!(b2.breakdown.draft_tokens > b1.breakdown.draft_tokens);

    // StreamDelta updates cached history_tokens incrementally without rebuilding ActivePathCache.
    state.apply_core_event(CoreEvent::StreamDelta {
        conversation_id: conv_id,
        message_id: a1_id,
        text_delta: "Cancellation drops the Future cleanly at the next await point.".into(),
        reasoning_delta: Some("Let me think carefully about Rust futures.".into()),
    });
    let during_stream = state.next_turn_context_budget("");
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds_before);
    assert!(during_stream.breakdown.history_tokens > b1.breakdown.history_tokens);

    // StreamFinished excludes completed reasoning from next-turn history_tokens.
    state.apply_core_event(CoreEvent::StreamFinished {
        conversation_id: conv_id,
        message_id: a1_id,
        usage: None,
        latency: None,
        status: MessageStatus::Complete,
    });
    let after_stream = state.next_turn_context_budget("");
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds_before);
    assert!(after_stream.breakdown.history_tokens < during_stream.breakdown.history_tokens);

    // model_params.system_prompt takes precedence over active_preset().system_prompt.
    state.active_preset_id = state.presets.first().map(|p| p.id);
    state.model_params.system_prompt = Some(
        "Custom per-thread system prompt that is significantly longer than a default preset."
            .repeat(10),
    );
    let with_custom = state.next_turn_context_budget("");
    state.model_params.system_prompt = None;
    let with_preset = state.next_turn_context_budget("");
    assert!(
        with_custom.breakdown.system_tokens > with_preset.breakdown.system_tokens,
        "model_params.system_prompt must be reflected in next_turn_context_budget"
    );
}

#[test]
fn message_text_cache_reuses_arc_buffers_and_bounds_entries() {
    let mut state = ShaleUiState::default();
    let conv1 = Conversation::new("Thread 1");
    let conv1_id = conv1.id;
    let u1 = Message::user(conv1_id, None, "Hello plain markdown");
    let u1_id = u1.id;
    let a1 = Message::assistant(
        conv1_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        DEFAULT_MODEL_ID,
        "Initial reply",
        MessageStatus::Streaming,
    );
    let a1_id = a1.id;
    let tree1 = ConversationTree::from_messages(conv1, vec![u1, a1]).expect("tree1");

    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree1),
    });

    let u1_first = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(u1_id))
            .expect("u1");
        state.message_content_shared(u1_id, &msg.content)
    };
    let a1_first = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(a1_id))
            .expect("a1");
        state.message_content_shared(a1_id, &msg.content)
    };
    assert_eq!(state.message_content_cache_allocations(), 2);

    // Repeated frame reads reuse the exact same Arc<str> pointer with zero allocations.
    let u1_second = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(u1_id))
            .expect("u1");
        state.message_content_shared(u1_id, &msg.content)
    };
    let a1_second = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(a1_id))
            .expect("a1");
        state.message_content_shared(a1_id, &msg.content)
    };
    assert!(Arc::ptr_eq(&u1_first, &u1_second));
    assert!(Arc::ptr_eq(&a1_first, &a1_second));
    assert_eq!(state.message_content_cache_allocations(), 2);

    // Reasoning-only delta must not reallocate cached content Arc<str>.
    state.apply_core_event(CoreEvent::StreamDelta {
        conversation_id: conv1_id,
        message_id: a1_id,
        text_delta: String::new(),
        reasoning_delta: Some("thinking...".into()),
    });
    let a1_after_reasoning = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(a1_id))
            .expect("a1");
        state.message_content_shared(a1_id, &msg.content)
    };
    assert!(Arc::ptr_eq(&a1_first, &a1_after_reasoning));
    assert_eq!(state.message_content_cache_allocations(), 2);

    // Non-empty text delta reallocates only the streaming message; sibling stays cached.
    state.apply_core_event(CoreEvent::StreamDelta {
        conversation_id: conv1_id,
        message_id: a1_id,
        text_delta: " with more tokens.".into(),
        reasoning_delta: None,
    });
    let u1_after_delta = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(u1_id))
            .expect("u1");
        state.message_content_shared(u1_id, &msg.content)
    };
    let a1_after_delta = {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|t| t.get(a1_id))
            .expect("a1");
        state.message_content_shared(a1_id, &msg.content)
    };
    assert!(Arc::ptr_eq(&u1_first, &u1_after_delta));
    assert!(!Arc::ptr_eq(&a1_first, &a1_after_delta));
    assert_eq!(a1_after_delta.as_ref(), "Initial reply with more tokens.");
    assert_eq!(state.message_content_cache_allocations(), 3);

    // Bounded eviction caps retained entries at MAX_CACHED_MESSAGE_TEXTS on long threads.
    for i in 0..(MAX_CACHED_MESSAGE_TEXTS + 32) {
        let id = MessageId::new();
        let text = format!("Plain message body {i}");
        let _ = state.message_content_shared(id, &text);
    }
    assert!(
        state.message_text_cache.borrow().entries.len() <= MAX_CACHED_MESSAGE_TEXTS,
        "message text cache must stay bounded at MAX_CACHED_MESSAGE_TEXTS"
    );

    // Switching conversations clears the cache.
    let conv2 = Conversation::new("Thread 2");
    let conv2_id = conv2.id;
    let u2 = Message::user(conv2_id, None, "Second conversation");
    let tree2 = ConversationTree::from_messages(conv2, vec![u2]).expect("tree2");
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree2),
    });
    assert!(state.message_text_cache.borrow().entries.is_empty());
}
