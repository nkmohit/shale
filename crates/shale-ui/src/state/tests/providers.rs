//! Tests of provider cards, their keys and the model picker.

use std::collections::HashSet;

use shale_core::late_keychain_note;
use shale_core::{CoreEvent, DiscoveredRuntimeSummary, ProviderConfig, ProviderId, ProviderKind};

use super::super::ShaleUiState;
use super::super::mcp::{McpBlankValue, McpSecretsForm};
use super::super::models::format_model_count;

use super::sample_model;

#[test]
fn format_model_count_uses_exact_singular_and_plural() {
    assert_eq!(format_model_count(0), "0 models");
    assert_eq!(format_model_count(1), "1 model");
    assert_eq!(format_model_count(2), "2 models");
    assert_eq!(format_model_count(4), "4 models");
    assert_eq!(format_model_count(42), "42 models");
    assert_eq!(format_model_count(1_000), "1,000 models");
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
fn secret_store_copy_helpers_reflect_keychain_and_volatile_modes() {
    let mut state = ShaleUiState::default();

    // Keychain-backed default wording
    assert!(state.empty_state_description().contains("OS keychain"));
    assert!(state.providers_settings_subtitle().contains("OS keychain"));
    let provider = ProviderConfig::for_kind(ProviderKind::OpenAi);
    assert_eq!(
        state.provider_key_storage_label(&provider),
        "Stored in OS Keychain"
    );
    assert_eq!(
        state.provider_api_key_placeholder(),
        "Enter API key (stored in OS keychain)"
    );
    assert!(
        state
            .mcp_secrets_help(McpSecretsForm::Add)
            .contains("OS keychain")
    );
    assert!(
        state
            .mcp_secrets_help(McpSecretsForm::Edit)
            .contains("OS keychain")
    );
    assert_eq!(
        state.mcp_secret_value_placeholder(McpBlankValue::New),
        "Secret value (masked)"
    );
    assert_eq!(
        state.mcp_secret_value_placeholder(McpBlankValue::KeepsSaved),
        "Leave blank to keep existing secret"
    );
    assert!(state.mcp_import_description().contains("OS keychain"));
    assert!(
        state
            .data_external_config_description()
            .contains("OS keychain")
    );

    // Transitioning to volatile triggers placeholder sync and updates all copy honestly.
    let eff = state.apply_core_event(CoreEvent::SecretStoreStatusChanged {
        volatile: true,
        reason: Some("no default keychain".into()),
    });
    assert!(eff.sync_secret_store_placeholders);
    assert!(
        state
            .empty_state_description()
            .contains("this session only")
    );
    assert!(
        state
            .empty_state_description()
            .contains("cleared on restart")
    );
    assert!(
        state
            .providers_settings_subtitle()
            .contains("this session only")
    );
    assert_eq!(state.provider_key_storage_label(&provider), "Session only");
    assert_eq!(
        state.provider_api_key_placeholder(),
        "Enter API key (session only — cleared on restart)"
    );
    assert!(
        state
            .mcp_secrets_help(McpSecretsForm::Add)
            .contains("this session only")
    );
    assert!(
        state
            .mcp_secrets_help(McpSecretsForm::Edit)
            .contains("this session only")
    );
    assert!(
        state
            .mcp_secrets_help(McpSecretsForm::Edit)
            .contains("including one in the OS keychain that Shale cannot read right now")
    );
    assert_eq!(
        state.mcp_secret_value_placeholder(McpBlankValue::New),
        "Secret value (masked, session only)"
    );
    assert_eq!(
        state.mcp_secret_value_placeholder(McpBlankValue::KeepsSaved),
        "Leave blank to keep saved secret"
    );
    assert!(state.mcp_import_description().contains("this session only"));
    assert!(
        state
            .data_external_config_description()
            .contains("this session only")
    );

    // "This session only" is not the whole truth if the keychain answers late.
    for text in [
        state.empty_state_description(),
        state.providers_settings_subtitle(),
        state.mcp_secrets_help(McpSecretsForm::Add),
        state.mcp_secrets_help(McpSecretsForm::Edit),
        state.mcp_secrets_help(McpSecretsForm::EditOtherTransport),
        state.mcp_secrets_help(McpSecretsForm::EditOtherServer),
        state.mcp_import_description(),
        state.data_external_config_description(),
    ] {
        assert!(text.ends_with(late_keychain_note!()), "{text}");
    }
    assert!(
        state
            .providers_settings_subtitle()
            .contains("cannot be read right now")
    );

    // Redundant volatile event does not re-trigger placeholder sync.
    let noop_eff = state.apply_core_event(CoreEvent::SecretStoreStatusChanged {
        volatile: true,
        reason: Some("still unavailable".into()),
    });
    assert!(!noop_eff.sync_secret_store_placeholders);

    // Restoring keychain triggers placeholder sync.
    let restore_eff = state.apply_core_event(CoreEvent::SecretStoreStatusChanged {
        volatile: false,
        reason: None,
    });
    assert!(restore_eff.sync_secret_store_placeholders);
    assert_eq!(
        state.provider_api_key_placeholder(),
        "Enter API key (stored in OS keychain)"
    );
}

#[test]
fn key_kept_in_memory_beside_a_working_keychain_is_labelled_session_only() {
    let mut state = ShaleUiState::default();
    let providers: Vec<ProviderConfig> = ["Declined", "Saved"]
        .into_iter()
        .map(|name| ProviderConfig {
            display_name: name.into(),
            ..ProviderConfig::for_kind(ProviderKind::OpenAiCompatible)
        })
        .collect();
    let ids: Vec<ProviderId> = providers.iter().map(|cfg| cfg.id).collect();
    for (session_only, expected) in [
        (
            vec![ids[0]],
            ["Session only · 0 models", "Keychain · 0 models"],
        ),
        (Vec::new(), ["Keychain · 0 models", "Keychain · 0 models"]),
    ] {
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers: providers.clone(),
            configured_keys: vec![ProviderKind::OpenAiCompatible],
            configured_provider_ids: ids.clone(),
            session_only_provider_ids: session_only,
        });
        assert!(!state.secret_store_volatile);
        let badges: Vec<String> = providers
            .iter()
            .map(|cfg| state.provider_status_badge(cfg))
            .collect();
        assert_eq!(badges, expected);
    }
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
        session_only_provider_ids: Vec::new(),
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
fn model_picker_and_arena_defaults_treat_online_openai_compatible_runtime_as_ready() {
    let mut state = ShaleUiState::loaded();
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
        session_only_provider_ids: Vec::new(),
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

    // Without a provider card it cannot be used yet, so it must not take a default column:
    // Run would fail for a user who chose nothing wrong.
    let targets = state.default_arena_targets();
    assert_eq!(targets.len(), 2);
    assert!(
        targets
            .iter()
            .all(|t| t.provider_kind == ProviderKind::Anthropic),
        "a runtime without a card must stay out of default_arena_targets(), got {targets:?}"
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
        session_only_provider_ids: Vec::new(),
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
    // With a card it can be used, so it is included alongside Anthropic.
    assert!(
        state
            .default_arena_targets()
            .iter()
            .any(|t| t.provider_id == Some(vllm_cfg_id))
    );
}
