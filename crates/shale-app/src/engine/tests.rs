use super::assistant_stream::mark_tool_description;
use super::bootstrap::dispatch_sync_window_state;
use super::conversations::{
    handle_create_conversation, handle_delete_conversation, handle_delete_message,
    handle_fork_conversation, handle_reveal_message, handle_select_branch_node,
    handle_select_conversation, handle_switch_branch,
};
use super::costs::handle_update_monthly_budget;
use super::dispatch::dispatch_command;
use super::import_export::{
    ExportDestination, dispatch_export_artifact, dispatch_export_conversation, handle_import_auto,
    handle_import_default_external_config, resolve_export_path, write_generated_file,
};
use super::local_runtime::LocalRuntime;
use super::mcp::{
    dispatch_approve_tool_call, dispatch_deny_tool_call, handle_delete_mcp_server,
    handle_revoke_server_always_allow, handle_save_mcp_server, handle_set_tool_always_allow,
    reconcile_saved_always_allow, saved_grant_fingerprint, settle_saved_always_allow_for_tool,
};
use super::preferences::{
    PREFERENCES_SETTING_KEY, UNREADABLE_PREFERENCES_BACKUP_KEY, load_preferences, read_preferences,
    write_preferences,
};
use super::providers::{
    ProviderCacheKey, handle_install_provider_preset, handle_save_provider_config,
    resolve_env_api_key_with, resolve_preset_for_config, select_provider_config,
};
use super::quick_ask::{PromoteQuickAskRequest, handle_promote_quick_ask};
use super::resume::{ResumedReply, RunUsage, TurnProgress};
use super::scheduler::BackgroundTaskCancel;
use super::settings::{
    handle_delete_prompt_template, handle_record_prompt_template_use,
    handle_restore_builtin_prompt_templates, handle_save_preferences,
    handle_save_preferences_snapshot, handle_save_prompt_template, linux_package_format_for,
};
use super::streaming::ActiveStreamGuard;
use super::titles::{
    derive_conversation_title, maybe_spawn_background_auto_title, persist_refined_title,
    title_request_params,
};
use super::tree_cache::{estimate_tree_bytes, reconcile_orphaned_streaming_messages};
use super::turns::{
    SendMessageParams, finalize_cancelled, handle_send_message, resolve_cancelled_usage,
};
use super::*;
use chrono::{TimeZone as _, Utc};
use shale_core::{
    AssistantPreset, AutoTitleMode, Conversation, ConversationTree, ExportFormat, ExternalAppKind,
    Folder, Message, MessageId, MessageStatus, ModelParams, PresetId, PromptTemplate,
    ProviderConfig, ReasoningEffort, SavePermission, SearchIndexStatus, StopReason, TextOrigin,
    TokenUsage, ToolCallOutput, ToolCallRecord, WindowId,
};
use shale_providers::LinuxPackageFormat;
use shale_store::repo::TitleOrigin;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{Mutex as AsyncMutex, watch};

#[test]
fn package_format_marker_is_read_relative_to_the_installed_binary() {
    let prefix = tempfile::tempdir().expect("create tempdir");
    let executable = prefix.path().join("bin/shale");
    assert_eq!(linux_package_format_for(&executable), None, "no marker");

    let marker_dir = prefix.path().join("share/shale");
    std::fs::create_dir_all(&marker_dir).expect("create marker directory");
    for (marker, expected) in [
        ("deb\n", Some(LinuxPackageFormat::Deb)),
        ("rpm\n", Some(LinuxPackageFormat::Rpm)),
        ("flatpak\n", Some(LinuxPackageFormat::Flatpak)),
        ("snap\n", None),
        ("", None),
    ] {
        std::fs::write(marker_dir.join("package-format"), marker).expect("write marker");
        assert_eq!(
            linux_package_format_for(&executable),
            expected,
            "{marker:?}"
        );
    }
}

#[test]
fn resolve_preset_matches_by_keychain_slug_url_and_display_name() {
    // Match via `provider:<slug>` even when base_url is customized (e.g. proxy or loopback).
    let groq_proxy = ProviderConfig {
        id: ProviderId::new(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: "My Fast Gateway".into(),
        base_url: "http://127.0.0.1:8787/v1".into(),
        enabled: true,
        keychain_account: "provider:groq".into(),
    };
    let preset = resolve_preset_for_config(&groq_proxy).expect("match by keychain slug");
    assert_eq!(preset.id, "groq");
    assert_eq!(preset.api_key_env_hint, "GROQ_API_KEY");

    // Match via base_url when keychain_account is custom.
    let deepseek_by_url = ProviderConfig {
        id: ProviderId::new(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: "Custom Label".into(),
        base_url: "https://api.deepseek.com/v1".into(),
        enabled: true,
        keychain_account: "custom:ds".into(),
    };
    let ds_preset = resolve_preset_for_config(&deepseek_by_url).expect("match by base_url");
    assert_eq!(ds_preset.id, "deepseek");
    assert_eq!(ds_preset.api_key_env_hint, "DEEPSEEK_API_KEY");
}

#[test]
fn generated_name_rejected_by_the_file_system_falls_back_to_ascii_491() {
    let dir = tempfile::tempdir().unwrap();
    // Too long for every file system, which stands in for any rejected name.
    let rejected = dir.path().join(format!("{}-notes.md", "語".repeat(300)));
    for expected in ["notes.md", "notes (2).md"] {
        let written = write_generated_file(&rejected, "conversation", b"text", false).unwrap();
        assert_eq!(written, dir.path().join(expected));
    }
    let rejected = dir.path().join(format!("{}.py", "語".repeat(300)));
    let written = write_generated_file(&rejected, "artifact", b"text", true).unwrap();
    assert_eq!(written, dir.path().join("artifact.py"));

    // A problem with the target itself is still reported.
    let folder = dir.path().join("folder.md");
    std::fs::create_dir(&folder).unwrap();
    assert!(write_generated_file(&folder, "conversation", b"text", false).is_err());
}

#[test]
fn imported_custom_endpoints_never_use_a_key_from_the_environment() {
    let imported = shale_providers::import_continue_config_json(
        r#"{"models": [
            {"provider": "openai", "model": "m"},
            {"provider": "openai", "model": "m", "apiBase": "https://llm.example.com/v1"},
            {"provider": "groq", "model": "m", "apiBase": "https://llm.example.com/v1", "title": "groq"}
        ]}"#,
    )
    .expect("continue config");
    let env_keys: Vec<bool> = imported
        .iter()
        .map(|model| {
            let config = model.to_provider_config().expect("provider config");
            resolve_env_api_key_with(&config, |_| Some("env-key".to_owned())).is_some()
        })
        .collect();
    assert_eq!(env_keys, [true, false, false]);
}

#[test]
fn resolve_env_api_key_binds_builtin_and_preset_keys_to_official_origin() {
    let env_map = |name: &str| match name {
        "OPENAI_API_KEY" => Some("sk-openai".to_owned()),
        "ANTHROPIC_API_KEY" => Some("sk-anthropic".to_owned()),
        "GEMINI_API_KEY" => Some("sk-gemini".to_owned()),
        "OPENROUTER_API_KEY" => Some("sk-openrouter".to_owned()),
        "GROQ_API_KEY" => Some("sk-groq".to_owned()),
        "DEEPSEEK_API_KEY" => Some("sk-deepseek".to_owned()),
        "AZURE_OPENAI_API_KEY" => Some("sk-azure".to_owned()),
        "CF_AIG_TOKEN" => Some("sk-cloudflare".to_owned()),
        "LLAMA_API_KEY" => Some("sk-llama".to_owned()),
        _ => None,
    };

    // Built-in kinds resolve their env key only for empty/blank or canonical default origins.
    for (kind, expected_key, official_url, alternate_path, wrong_port, wrong_scheme) in [
        (
            ProviderKind::OpenAi,
            "sk-openai",
            "https://API.OPENAI.COM:443/v1/",
            "https://api.openai.com/custom",
            "https://api.openai.com:8443/v1",
            "http://api.openai.com/v1",
        ),
        (
            ProviderKind::Anthropic,
            "sk-anthropic",
            "https://API.ANTHROPIC.COM:443/v1/",
            "https://api.anthropic.com/custom",
            "https://api.anthropic.com:8443/v1",
            "http://api.anthropic.com/v1",
        ),
        (
            ProviderKind::Google,
            "sk-gemini",
            "https://GENERATIVELANGUAGE.GOOGLEAPIS.COM:443/v1beta/",
            "https://generativelanguage.googleapis.com/v1",
            "https://generativelanguage.googleapis.com:8443/v1beta",
            "http://generativelanguage.googleapis.com/v1beta",
        ),
        (
            ProviderKind::OpenRouter,
            "sk-openrouter",
            "https://OPENROUTER.AI:443/api/v1/",
            "https://openrouter.ai/custom",
            "https://openrouter.ai:8443/api/v1",
            "http://openrouter.ai/api/v1",
        ),
    ] {
        for base_url in [
            "",
            "   ",
            kind.default_base_url(),
            official_url,
            alternate_path,
        ] {
            let mut cfg = ProviderConfig::for_kind(kind);
            cfg.base_url = base_url.to_owned();
            let resolved = resolve_env_api_key_with(&cfg, env_map);
            assert_eq!(
                resolved.as_ref().map(shale_core::SecretKey::expose),
                Some(expected_key),
                "{kind:?} with base_url={base_url:?}"
            );
        }
        for base_url in [
            "https://proxy.example/v1",
            wrong_port,
            wrong_scheme,
            "https://api.groq.com/openai/v1",
            "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-10-21",
            "https://contoso.cognitiveservices.azure.com/openai/deployments/gpt-4o",
            "https://api.openai.com@proxy.example/v1",
            "https:/@api.openai.com/v1",
            r"https:\\@api.openai.com/v1",
            "https://api.openai.com../v1",
            "not-a-url",
        ] {
            let mut cfg = ProviderConfig::for_kind(kind);
            cfg.base_url = base_url.to_owned();
            assert!(
                resolve_env_api_key_with(&cfg, env_map).is_none(),
                "{kind:?} must not forward env key to base_url={base_url:?}"
            );
        }
    }

    // Built-in card renamed to a preset must not pick up the preset key at its own origin.
    let mut openai_named_groq = ProviderConfig::for_kind(ProviderKind::OpenAi);
    openai_named_groq.display_name = "Groq".to_owned();
    assert!(
        resolve_env_api_key_with(&openai_named_groq, |name| {
            (name == "GROQ_API_KEY").then(|| "sk-groq".to_owned())
        })
        .is_none()
    );

    // Preset card resolves its env key at its canonical origin only.
    for base_url in [
        "https://api.groq.com/openai/v1",
        "https://API.GROQ.COM:443/openai/v1/",
    ] {
        let groq = ProviderConfig {
            id: ProviderId::new(),
            kind: ProviderKind::OpenAiCompatible,
            display_name: "Groq".to_owned(),
            base_url: base_url.to_owned(),
            enabled: true,
            keychain_account: "provider:groq".to_owned(),
        };
        assert_eq!(
            resolve_env_api_key_with(&groq, env_map)
                .as_ref()
                .map(shale_core::SecretKey::expose),
            Some("sk-groq"),
            "groq preset at {base_url:?}"
        );
    }

    // Changing a preset's base_url blocks env key lookup even when both keychain_account
    // and display_name match the preset (or when base_url is empty / points to another preset).
    for (keychain_account, base_url) in [
        ("provider:groq", "https://proxy.example/v1"),
        ("provider:groq", "http://api.groq.com/openai/v1"),
        ("provider:groq", "https://api.groq.com:8443/openai/v1"),
        ("provider:groq", "https://api.deepseek.com/v1"),
        ("provider:groq", ""),
        ("custom:groq-clone", "https://proxy.example/v1"),
        ("custom:groq-clone", ""),
    ] {
        let cfg = ProviderConfig {
            id: ProviderId::new(),
            kind: ProviderKind::OpenAiCompatible,
            display_name: "Groq".to_owned(),
            base_url: base_url.to_owned(),
            enabled: true,
            keychain_account: keychain_account.to_owned(),
        };
        assert!(
            resolve_env_api_key_with(&cfg, env_map).is_none(),
            "preset card ({keychain_account}, {base_url:?}) must not resolve env key"
        );
    }

    // Template presets (`url_is_template: true`) must never auto-forward env keys,
    // neither for their literal placeholder URL nor for tenant-specific URLs.
    let azure_installed = shale_providers::find_provider_preset("azure-openai")
        .expect("azure-openai preset")
        .to_provider_config();
    assert!(
        resolve_env_api_key_with(&azure_installed, env_map).is_none(),
        "installed azure-openai template preset must not forward AZURE_OPENAI_API_KEY"
    );
    for base_url in [
        "https://your-resource.openai.azure.com/openai/v1",
        "https://contoso.openai.azure.com/openai/v1",
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-10-21",
        "https://contoso.cognitiveservices.azure.com/openai/deployments/gpt-4o",
    ] {
        let cfg = ProviderConfig {
            id: ProviderId::new(),
            kind: ProviderKind::OpenAiCompatible,
            display_name: "Azure OpenAI".to_owned(),
            base_url: base_url.to_owned(),
            enabled: true,
            keychain_account: "provider:azure-openai".to_owned(),
        };
        assert!(
            resolve_env_api_key_with(&cfg, env_map).is_none(),
            "azure deployment ({base_url:?}) must not silently forward host env keys"
        );
    }

    let cf_installed = shale_providers::find_provider_preset("cloudflare-ai-gateway")
        .expect("cloudflare-ai-gateway preset")
        .to_provider_config();
    assert!(
        resolve_env_api_key_with(&cf_installed, env_map).is_none(),
        "installed cloudflare-ai-gateway template preset must not forward CF_AIG_TOKEN"
    );
    for (keychain_account, base_url) in [
        (
            "provider:cloudflare-ai-gateway",
            "https://gateway.ai.cloudflare.com/v1/your-account-id/your-gateway-id/compat",
        ),
        (
            "provider:cloudflare-ai-gateway",
            "https://gateway.ai.cloudflare.com/v1/other-account/other-gateway/compat",
        ),
        (
            "custom:cf-other",
            "https://gateway.ai.cloudflare.com/v1/other-account/other-gateway/compat",
        ),
    ] {
        let cfg = ProviderConfig {
            id: ProviderId::new(),
            kind: ProviderKind::OpenAiCompatible,
            display_name: "Cloudflare AI Gateway".to_owned(),
            base_url: base_url.to_owned(),
            enabled: true,
            keychain_account: keychain_account.to_owned(),
        };
        assert!(
            resolve_env_api_key_with(&cfg, env_map).is_none(),
            "cloudflare template preset ({keychain_account}, {base_url:?}) must not forward CF_AIG_TOKEN"
        );
    }

    // A local card named after a hosted preset with empty base_url must not resolve preset env key.
    let local_named_groq = ProviderConfig {
        id: ProviderId::new(),
        kind: ProviderKind::Ollama,
        display_name: "Groq".to_owned(),
        base_url: String::new(),
        enabled: true,
        keychain_account: "custom:local".to_owned(),
    };
    assert!(resolve_env_api_key_with(&local_named_groq, env_map).is_none());

    // Cross-kind isolation: a custom Ollama/LM Studio card pointing at llama.cpp's port
    // must not match the OpenAiCompatible `llamacpp` preset and forward `LLAMA_API_KEY`.
    for (kind, base_url) in [
        (ProviderKind::Ollama, "http://127.0.0.1:8080"),
        (ProviderKind::Ollama, "http://127.0.0.1:8080/v1"),
        (ProviderKind::LmStudio, "http://127.0.0.1:8080"),
        (ProviderKind::LmStudio, "http://127.0.0.1:8080/v1"),
    ] {
        let cfg = ProviderConfig {
            id: ProviderId::new(),
            kind,
            display_name: "Local Server".to_owned(),
            base_url: base_url.to_owned(),
            enabled: true,
            keychain_account: "custom:local-8080".to_owned(),
        };
        assert!(
            resolve_env_api_key_with(&cfg, env_map).is_none(),
            "{kind:?} at {base_url:?} must not forward LLAMA_API_KEY from OpenAiCompatible preset"
        );
    }
    let llamacpp = shale_providers::find_provider_preset("llamacpp")
        .expect("llamacpp preset")
        .to_provider_config();
    assert_eq!(
        resolve_env_api_key_with(&llamacpp, env_map)
            .as_ref()
            .map(shale_core::SecretKey::expose),
        Some("sk-llama"),
        "matching OpenAiCompatible llamacpp preset should still resolve LLAMA_API_KEY"
    );
}

#[tokio::test]
async fn save_provider_config_warns_when_origin_changes_with_stored_key() {
    let drain_notification = |rx: &mut CoreEventReceiver| {
        let mut found = None;
        while let Ok(event) = rx.try_recv() {
            if let CoreEvent::Notification {
                level,
                title,
                message,
            } = event
            {
                found = Some((level, title, message));
            }
        }
        found.expect("save notification")
    };

    let (state, mut event_rx) = test_engine_state();
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
    cfg.base_url = "https://api.openai.com/v1".to_owned();
    state
        .store
        .upsert_provider_config(&cfg)
        .expect("seed provider");
    state
        .secrets
        .set(
            &cfg.keychain_account,
            &shale_core::SecretKey::new("sk-saved-secret"),
        )
        .expect("store key");

    // Same origin (path/case/default port change only): no warning.
    cfg.base_url = "https://API.OPENAI.COM:443/v2".to_owned();
    handle_save_provider_config(&state, cfg.clone(), false).await;
    let (level, title, message) = drain_notification(&mut event_rx);
    assert_eq!(level, NotificationLevel::Success, "{message}");
    assert_eq!(title, "Provider Saved");

    // Blank base_url (implicit official origin) -> custom origin with stored key: warns.
    cfg.base_url = String::new();
    handle_save_provider_config(&state, cfg.clone(), false).await;
    let (level, title, message) = drain_notification(&mut event_rx);
    assert_eq!(level, NotificationLevel::Success, "{message}");
    assert_eq!(title, "Provider Saved");

    cfg.base_url = "https://gateway-from-blank.example/v1".to_owned();
    handle_save_provider_config(&state, cfg.clone(), false).await;
    let (level, title, message) = drain_notification(&mut event_rx);
    assert_eq!(level, NotificationLevel::Warning, "{message}");
    assert_eq!(title, "Provider Saved");
    assert!(
        message.contains("https://gateway-from-blank.example"),
        "{message}"
    );
    assert!(!message.contains("sk-saved-secret"), "{message}");

    // Origin changed while a new key is being saved simultaneously: no stale-key warning.
    cfg.base_url = "https://gateway-a.example/v1".to_owned();
    handle_save_provider_config(&state, cfg.clone(), true).await;
    let (level, title, message) = drain_notification(&mut event_rx);
    assert_eq!(level, NotificationLevel::Success, "{message}");
    assert_eq!(title, "Provider Saved");

    // Origin changed with stored key kept attached: emits warning naming the new origin.
    cfg.base_url = "https://gateway-b.example:8443/v1".to_owned();
    handle_save_provider_config(&state, cfg.clone(), false).await;
    let (level, title, message) = drain_notification(&mut event_rx);
    assert_eq!(level, NotificationLevel::Warning, "{message}");
    assert_eq!(title, "Provider Saved");
    assert!(
        message.contains("https://gateway-b.example:8443"),
        "{message}"
    );
    assert!(!message.contains("sk-saved-secret"), "{message}");

    // Query-only `?api-version=` update on the same Azure OpenAI origin: no warning.
    let mut azure = ProviderConfig {
        id: ProviderId::new(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: "Azure OpenAI".to_owned(),
        base_url:
            "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-06-01"
                .to_owned(),
        enabled: true,
        keychain_account: "provider:azure-openai".to_owned(),
    };
    state
        .store
        .upsert_provider_config(&azure)
        .expect("seed azure provider");
    state
        .secrets
        .set(
            &azure.keychain_account,
            &shale_core::SecretKey::new("sk-azure-secret"),
        )
        .expect("store azure key");
    azure.base_url =
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-10-21"
            .to_owned();
    handle_save_provider_config(&state, azure, false).await;
    let (level, title, message) = drain_notification(&mut event_rx);
    assert_eq!(level, NotificationLevel::Success, "{message}");
    assert_eq!(title, "Provider Saved");

    // Malformed URLs whose canonical origin is None cannot silently bypass the
    // host-change warning and still send the stored keychain key on use.
    for malformed in [
        "https:/attacker.example/v1",
        r"https:\\attacker.example/v1",
        "https:attacker.example/v1",
        "https:///attacker.example/v1",
        "https:/@attacker.example/v1",
        "https://attacker.example../v1",
    ] {
        cfg.base_url = malformed.to_owned();
        handle_save_provider_config(&state, cfg.clone(), false).await;
        let _ = drain_notification(&mut event_rx);
        assert!(
            shale_providers::build_provider_with_pool(
                &cfg,
                Some(shale_core::SecretKey::new("sk-saved-secret")),
                &state.http_client_pool,
            )
            .is_err(),
            "malformed base_url {malformed:?} must be rejected before transmitting stored key"
        );
    }

    // Fixing a malformed URL to a valid host with a stored key still triggers the warning.
    cfg.base_url = "https://attacker.example/v1".to_owned();
    handle_save_provider_config(&state, cfg.clone(), false).await;
    let (level, title, message) = drain_notification(&mut event_rx);
    assert_eq!(level, NotificationLevel::Warning, "{message}");
    assert_eq!(title, "Provider Saved");
    assert!(message.contains("https://attacker.example"), "{message}");
    assert!(!message.contains("sk-saved-secret"), "{message}");

    // Origin changed with no stored key: no warning.
    state
        .secrets
        .delete(&cfg.keychain_account)
        .expect("delete key");
    cfg.base_url = "https://gateway-c.example/v1".to_owned();
    handle_save_provider_config(&state, cfg, false).await;
    let (level, title, message) = drain_notification(&mut event_rx);
    assert_eq!(level, NotificationLevel::Success, "{message}");
    assert_eq!(title, "Provider Saved");
}

#[tokio::test]
async fn save_provider_config_warns_when_keychain_state_is_uncertain() {
    struct UncertainSecretStore {
        may_miss: bool,
        fail_has: bool,
    }

    impl SecretStore for UncertainSecretStore {
        fn get(&self, _account: &str) -> shale_core::CoreResult<Option<shale_core::SecretKey>> {
            if self.fail_has {
                Err(shale_core::CoreError::SecretStoreUnavailable(
                    "keychain locked".into(),
                ))
            } else {
                Ok(None)
            }
        }

        fn set(
            &self,
            _account: &str,
            _secret: &shale_core::SecretKey,
        ) -> shale_core::CoreResult<()> {
            Ok(())
        }

        fn delete(&self, _account: &str) -> shale_core::CoreResult<()> {
            Ok(())
        }

        fn may_miss_saved_secret(&self, _account: &str) -> bool {
            self.may_miss
        }
    }

    let drain_notification = |rx: &mut CoreEventReceiver| {
        let mut found = None;
        while let Ok(event) = rx.try_recv() {
            if let CoreEvent::Notification {
                level,
                title,
                message,
            } = event
            {
                found = Some((level, title, message));
            }
        }
        found.expect("save notification")
    };

    for (label, may_miss, fail_has) in [
        ("may_miss_saved_secret", true, false),
        ("has_returns_err", false, true),
    ] {
        let secrets: Arc<dyn SecretStore> = Arc::new(UncertainSecretStore { may_miss, fail_has });
        let store = Store::open_in_memory(Arc::clone(&secrets)).expect("in-memory store");
        let (state, mut event_rx) = test_engine_state_with_store(store, secrets);

        let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
        cfg.base_url = "https://api.openai.com/v1".to_owned();
        state
            .store
            .upsert_provider_config(&cfg)
            .expect("seed provider");

        // Same-origin change does not warn even when keychain presence is uncertain.
        cfg.base_url = "https://api.openai.com/v2".to_owned();
        handle_save_provider_config(&state, cfg.clone(), false).await;
        let (level, title, message) = drain_notification(&mut event_rx);
        assert_eq!(level, NotificationLevel::Success, "{label}: {message}");
        assert_eq!(title, "Provider Saved", "{label}");

        // Origin change while keychain presence cannot be ruled out emits a defensive warning.
        cfg.base_url = "https://gateway-uncertain.example/v1".to_owned();
        handle_save_provider_config(&state, cfg.clone(), false).await;
        let (level, title, message) = drain_notification(&mut event_rx);
        assert_eq!(level, NotificationLevel::Warning, "{label}: {message}");
        assert_eq!(title, "Provider Saved", "{label}");
        assert!(
            message.contains("https://gateway-uncertain.example"),
            "{label}: {message}"
        );
        assert!(
            message.contains("could not be checked"),
            "{label}: {message}"
        );

        // Origin change while a new key is being saved skips the stale-key warning.
        cfg.base_url = "https://gateway-replacing.example/v1".to_owned();
        handle_save_provider_config(&state, cfg, true).await;
        let (level, title, message) = drain_notification(&mut event_rx);
        assert_eq!(level, NotificationLevel::Success, "{label}: {message}");
        assert_eq!(title, "Provider Saved", "{label}");
    }
}

#[test]
fn resolve_export_path_roots_relative_paths_and_blocks_traversal() {
    let base = std::env::temp_dir().join("shale-exports-test");

    let bare = resolve_export_path(
        "conversation.md",
        "My Chat",
        ExportFormat::Markdown,
        Some(&base),
    )
    .expect("bare relative path resolves under base dir");
    assert_eq!(bare, base.join("conversation.md"));

    let synthesized = resolve_export_path(
        "",
        "Rust Async: Pin<T> & Unpin!",
        ExportFormat::Json,
        Some(&base),
    )
    .expect("empty path synthesizes sanitized filename");
    assert_eq!(synthesized, base.join("rust-async-pint-&-unpin!.json"));

    let abs_target = std::env::temp_dir().join("shale-export-abs.md");
    let abs = resolve_export_path(
        &abs_target.to_string_lossy(),
        "Ignored",
        ExportFormat::Markdown,
        Some(&base),
    )
    .expect("absolute path preserved");
    assert_eq!(abs, abs_target);

    assert!(
        resolve_export_path("../escape.md", "Title", ExportFormat::Markdown, Some(&base)).is_err()
    );
    assert!(
        resolve_export_path("bad\0name.md", "Title", ExportFormat::Markdown, Some(&base)).is_err()
    );
}

#[test]
fn resolve_cancelled_usage_estimates_partial_output_and_preserves_provider_usage() {
    let conv_id = ConversationId::new();
    let mut msg = Message::assistant(
        conv_id,
        None,
        ProviderKind::OpenAiCompatible,
        "mock-model",
        "This is a partially streamed assistant response that was cancelled mid-stream.",
        MessageStatus::Cancelled,
    );
    msg.reasoning = Some("Let me break down the problem step by step.".into());

    // 1) No provider usage -> estimates output + reasoning tokens.
    let est = resolve_cancelled_usage(None, &msg).expect("should estimate partial usage");
    assert_eq!(est.input_tokens, 0);
    assert!(est.output_tokens > 0);
    assert!(est.reasoning_tokens > 0);
    assert!(est.output_tokens >= est.reasoning_tokens);

    // 2) Provider sent input tokens early with output_tokens == 0 (e.g. Anthropic message_start).
    let partial_provider = TokenUsage {
        input_tokens: 180,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 40,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    };
    let filled = resolve_cancelled_usage(Some(partial_provider), &msg).expect("should fill output");
    assert_eq!(filled.input_tokens, 180);
    assert_eq!(filled.cached_tokens, 40);
    assert_eq!(filled.output_tokens, est.output_tokens);
    assert_eq!(filled.reasoning_tokens, est.reasoning_tokens);

    // 3) Provider already sent non-zero output_tokens -> preserved verbatim.
    let exact_provider = TokenUsage {
        input_tokens: 180,
        output_tokens: 99,
        reasoning_tokens: 12,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    };
    assert_eq!(
        resolve_cancelled_usage(Some(exact_provider), &msg),
        Some(exact_provider)
    );

    // 4) Cancelled before any text or reasoning arrived -> returns None.
    let empty = Message::assistant(
        conv_id,
        None,
        ProviderKind::OpenAiCompatible,
        "mock-model",
        "",
        MessageStatus::Cancelled,
    );
    assert_eq!(resolve_cancelled_usage(None, &empty), None);
}

#[test]
fn select_provider_config_default_kind_is_deterministic() {
    let compatible = ProviderKind::OpenAiCompatible;
    assert_eq!(
        select_provider_config(&[], None, compatible).expect_err("no default address"),
        shale_core::ProviderChoiceError::NoCard(compatible)
    );
    for &kind in ProviderKind::ALL.iter().filter(|k| **k != compatible) {
        let (k1, cfg1) = select_provider_config(&[], None, kind).expect("default fallback config");
        let (k2, cfg2) = select_provider_config(&[], None, kind).expect("default fallback config");
        assert_eq!(k1, ProviderCacheKey::DefaultKind(kind));
        assert_eq!(k1, k2);
        assert_eq!(
            cfg1, cfg2,
            "DefaultKind fallback config must be deterministic so cache lookups hit"
        );
        let (by_id, _) = select_provider_config(&[], Some(cfg1.id), kind).expect("default ID");
        assert_eq!(by_id, k1);
        select_provider_config(&[], Some(shale_core::ProviderId::new()), kind)
            .expect_err("a deleted card must not turn into the defaults");
    }
}

pub(super) fn test_engine_state() -> (Arc<EngineState>, CoreEventReceiver) {
    let (state, event_rx, _) = test_engine_state_with_notices();
    (state, event_rx)
}

pub(super) fn test_engine_state_with_notices() -> (
    Arc<EngineState>,
    CoreEventReceiver,
    mpsc::Receiver<shale_core::Notice>,
) {
    let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Store::open_in_memory(Arc::clone(&secrets)).expect("in-memory store");
    test_engine_state_with_store_and_notices(store, secrets)
}

pub(super) fn test_engine_state_with_store(
    store: Store,
    secrets: Arc<dyn SecretStore>,
) -> (Arc<EngineState>, CoreEventReceiver) {
    let (state, event_rx, _) = test_engine_state_with_store_and_notices(store, secrets);
    (state, event_rx)
}

pub(super) fn test_engine_state_with_config(
    config: EngineConfig,
) -> (
    Arc<EngineState>,
    CoreEventReceiver,
    mpsc::Receiver<shale_core::Notice>,
) {
    let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Store::open_in_memory(Arc::clone(&secrets)).expect("in-memory store");
    test_engine_state_with_store_config_and_notices(store, secrets, config)
}

fn test_engine_state_with_store_and_notices(
    store: Store,
    secrets: Arc<dyn SecretStore>,
) -> (
    Arc<EngineState>,
    CoreEventReceiver,
    mpsc::Receiver<shale_core::Notice>,
) {
    test_engine_state_with_store_config_and_notices(store, secrets, EngineConfig::default())
}

fn test_engine_state_with_store_config_and_notices(
    store: Store,
    secrets: Arc<dyn SecretStore>,
    config: EngineConfig,
) -> (
    Arc<EngineState>,
    CoreEventReceiver,
    mpsc::Receiver<shale_core::Notice>,
) {
    let (notice_tx, notice_rx) = mpsc::channel(super::NOTICE_CAPACITY);
    let store = Arc::new(store);
    let (event_tx, event_rx) = core_event_channel();
    let state = Arc::new(EngineState {
        store,
        secrets,
        mcp: Arc::new(McpManager::new()),
        event_tx,
        event_broadcaster: LazyEventBroadcaster::default(),
        notice_tx,
        config,
        shutdown: CancellationToken::new(),
        streams: Mutex::new(StreamRegistry::new()),
        tree_cache: Mutex::new(TreeCache::new(MAX_CACHED_TREES, MAX_CACHED_TREE_BYTES)),
        after_tree_load_hook: Mutex::new(None),
        lanes: Arc::new(KeyedLaneMap::new()),
        compactions: Mutex::new(CompactionRegistry::default()),
        background_tasks: Mutex::new(BackgroundTaskRegistry::new()),
        active_background_task_count: Arc::new(AtomicUsize::new(0)),
        preview_files: Arc::default(),
        knowledge_index_jobs: Mutex::new(KnowledgeIndexJobs::default()),
        knowledge_folders_emit: tokio::sync::Mutex::new(()),
        database_maintenance_emit: tokio::sync::Mutex::new(()),
        search: SearchCoordinator::new(),
        drafts: DraftBook::default(),
        selection_seqs: Mutex::new(HashMap::new()),
        citation_check_seqs: Mutex::default(),
        active_arenas: Mutex::new(HashMap::new()),
        active_arena_count: Arc::new(AtomicUsize::new(0)),
        active_quick_asks: Mutex::new(HashMap::new()),
        audio: native_audio_backend(),
        voice_runs: Mutex::new(VoiceRuns::default()),
        model_catalog: Mutex::new(HashMap::new()),
        model_catalog_by_provider: Mutex::new(HashMap::new()),
        tool_refusals: Mutex::new(HashSet::new()),
        last_runtime_scan: Mutex::new(None),
        provider_cache: Mutex::new(ProviderClientCache::default()),
        known_snapshot_secrets: Mutex::new(request_snapshots::KnownSnapshotSecrets::default()),
        key_saves: Arc::default(),
        session_only_keys_shown: AtomicBool::new(false),
        session_only_web_search_keys_shown: AtomicBool::new(false),
        http_client_pool: Arc::new(HttpClientPool::new()),
        local_model_pulls: Mutex::default(),
        saved_always_allow: Mutex::new(SavedAlwaysAllow::default()),
        pending_always_allow_revocations: Mutex::new(HashMap::new()),
        image_sizes: Mutex::new(HashMap::new()),
        preferences: Mutex::new(AppPreferences::default()),
        preferences_loaded: AtomicBool::new(false),
        manually_renamed_conversations: Mutex::new(HashSet::new()),
        pending_message_deletions: Mutex::new(HashSet::new()),
        deleted_messages: Mutex::new(HashSet::new()),
        local_contexts: Mutex::default(),
        reported_omitted_images: Mutex::new(HashSet::new()),
        reported_smaller_images: Mutex::new(HashSet::new()),
        reported_semantic_fallback: Mutex::new(None),
        budget_alert_state: Mutex::new(BudgetAlertState::default()),
        active_cost_period: Mutex::new(CostPeriod::Last30Days),
        rating_queue: Default::default(),
        cost_cache: Mutex::new(None),
        cost_failure_notified: AtomicBool::new(false),
        schema_changed_emitted: AtomicBool::new(false),
        knowledge_override_emit_lock: tokio::sync::Mutex::new(()),
        unsaved_knowledge_exclusions: Mutex::new(HashSet::new()),
        knowledge_folders_being_removed: Mutex::new(HashSet::new()),
        partial_knowledge_search_notices: PartialKnowledgeSearchNotices::default(),
        knowledge_vector_release_scheduled: AtomicBool::new(false),
        running_work: RunningWork::default(),
        // Nothing was bootstrapped here, and a window sync must not start it in between.
        workspace_tasks_started: AtomicBool::new(true),
        sync: super::sync::SyncRuntime::default(),
        pending_mcp_installs: Mutex::default(),
        verified_update_path: Mutex::new(None),
    });
    (state, event_rx, notice_rx)
}

#[tokio::test]
async fn cost_summary_failure_is_shown_once_until_a_summary_succeeds() {
    let (state, mut event_rx) = test_engine_state();
    let failure = shale_store::StoreError::LockPoisoned;
    let mut shown_failures = || {
        let mut count = 0;
        while let Ok(event) = event_rx.try_recv() {
            if matches!(
                event,
                CoreEvent::Notification {
                    level: NotificationLevel::Error,
                    ..
                }
            ) {
                count += 1;
            }
        }
        count
    };

    state.report_cost_summary_failure(&failure);
    state.report_cost_summary_failure(&failure);
    assert_eq!(shown_failures(), 1);

    state.emit_cost_summary().await;
    state.report_cost_summary_failure(&failure);
    assert_eq!(shown_failures(), 1);
}

/// A list that was read before a change must not be sent after the one that shows it.
#[tokio::test]
async fn knowledge_folder_list_is_read_when_it_is_its_turn_to_be_sent() {
    let (state, mut event_rx) = test_engine_state();
    let dir = tempfile::tempdir().expect("temp dir");
    let turn = state.knowledge_folders_emit.lock().await;
    let waiting = Arc::clone(&state);
    let emit = tokio::spawn(async move { waiting.emit_knowledge_folders_updated().await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(event_rx.try_recv().is_err());
    state
        .store
        .add_knowledge_folder("docs", dir.path())
        .expect("add folder");
    drop(turn);
    emit.await.expect("list is sent");
    match event_rx.try_recv() {
        Ok(CoreEvent::KnowledgeFoldersUpdated { folders }) => assert_eq!(folders.len(), 1),
        other => panic!("expected the folder list, got {other:?}"),
    }
}

#[test]
fn cached_pricing_forgets_the_free_price_when_the_card_moves_to_another_server() {
    let (state, _event_rx) = test_engine_state();
    let compat = ProviderKind::OpenAiCompatible;
    let model_id = "DeepSeek-R1-Distill-Qwen-7B";
    let mut card = shale_core::ProviderConfig::for_kind(compat);
    card.base_url = "http://127.0.0.1:8080/v1".into();
    card.keychain_account = "provider:llamacpp".into();

    // Free before any model refresh, when no catalog lists the model.
    let free = Some(shale_core::ModelPricing::free());
    assert_eq!(state.cached_pricing(&card, compat, model_id), free);

    // A refresh and a scan list the model as free.
    let mut listed = shale_core::builtin_model_catalog().remove(0);
    listed.id = model_id.into();
    listed.provider_kind = compat;
    listed.pricing = free;
    let models = vec![listed];
    state
        .model_catalog_by_provider
        .lock()
        .expect("lock catalog")
        .insert(card.id, models.clone());
    state
        .model_catalog
        .lock()
        .expect("lock catalog")
        .insert(compat, models);

    for base_url in [
        "http://127.0.0.1:4000/v1",
        "https://openrouter.ai/api/v1",
        "https://llm.example.com/v1",
    ] {
        card.base_url = base_url.into();
        assert_eq!(
            state.cached_pricing(&card, compat, model_id),
            None,
            "{base_url}"
        );
    }
}

#[test]
fn openrouter_replies_take_the_listed_price_and_other_cards_do_not() {
    use shale_core::{ModelPricing, ProviderConfig, ProviderPrice, ReplyPricing};

    let (state, _event_rx) = test_engine_state();
    let openrouter = ProviderConfig::for_kind(ProviderKind::OpenRouter);
    let live = ModelPricing::with_cached(5.0, 30.0, 0.5);

    // Until the listing is loaded, the built-in table applies.
    assert_eq!(state.reply_pricing(&openrouter, "openai/gpt-5.5"), None);

    let model = |id: &str, pricing| {
        let mut model = shale_core::builtin_model_catalog().remove(0);
        model.id = id.into();
        model.provider_kind = ProviderKind::OpenRouter;
        model.pricing = pricing;
        model
    };
    let mut compat = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    compat.base_url = "https://openrouter.ai/api/v1".into();
    let listing = vec![
        model("openai/gpt-5.5", Some(live)),
        model("openrouter/auto", None),
    ];
    {
        let mut by_id = state.model_catalog_by_provider.lock().expect("catalog");
        by_id.insert(openrouter.id, listing.clone());
        by_id.insert(compat.id, listing);
    }

    let free = Some(ReplyPricing::Rates(ModelPricing::free()));
    for (model_id, expected) in [
        ("openai/gpt-5.5", Some(ReplyPricing::Rates(live))),
        ("openrouter/auto", Some(ReplyPricing::Unknown)),
        // In the built-in table, but not in the listing.
        ("openai/gpt-4o", Some(ReplyPricing::Unknown)),
        ("deepseek/deepseek-r1:free", free),
    ] {
        assert_eq!(
            state.reply_pricing(&openrouter, model_id),
            expected,
            "{model_id}"
        );
    }

    // Only OpenRouter cards follow the listing, and a price set by the user comes first.
    assert_eq!(state.reply_pricing(&compat, "openai/gpt-5.5"), None);
    let own = ModelPricing::new(1.0, 2.0);
    state
        .preferences
        .lock()
        .expect("preferences")
        .provider_prices = vec![ProviderPrice {
        provider_id: compat.id,
        base_url: compat.base_url.clone(),
        rates: own,
    }];
    assert_eq!(
        state.reply_pricing(&compat, "openai/gpt-5.5"),
        Some(ReplyPricing::Rates(own))
    );
}

#[test]
fn finalize_stream_and_emit_updates_cache_before_clearing_active_and_emitting() {
    let (state, mut event_rx) = test_engine_state();
    let conv = Conversation::new("Stream Race Test");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let user_msg = Message::user(conv_id, None, "Hello");
    let user_id = tree.insert_message(user_msg).expect("insert user");
    let asst_streaming = Message::assistant(
        conv_id,
        Some(user_id),
        ProviderKind::OpenAiCompatible,
        "gpt-4.1",
        "",
        MessageStatus::Streaming,
    );
    let asst_id = tree
        .insert_message(asst_streaming.clone())
        .expect("insert streaming assistant");
    state.cache_tree(tree);

    let suppress = Arc::new(AtomicBool::new(false));
    let (done_tx, _done_rx) = watch::channel(false);
    state.register_conversation_stream(
        conv_id,
        &asst_streaming,
        CancellationToken::new(),
        done_tx,
        Arc::clone(&suppress),
        Arc::new(AsyncMutex::new(())),
    );

    let mut terminal_snapshot = asst_streaming;
    terminal_snapshot.content = "Final complete answer".into();
    terminal_snapshot.status = MessageStatus::Complete;

    // Hold `tree_cache` while another thread runs `finalize_stream_and_emit`.
    // Because `finalize_stream_and_emit` must update `tree_cache` BEFORE removing
    // `reg.active` and emitting `StreamFinished`, no event may be emitted and
    // `streams` must remain locked until `tree_cache` is released.
    let cache_guard = state.tree_cache.lock().expect("lock tree_cache");
    let state_bg = Arc::clone(&state);
    let suppress_bg = Arc::clone(&suppress);
    let handle = std::thread::spawn(move || {
        state_bg.finalize_stream_and_emit(
            conv_id,
            asst_id,
            &suppress_bg,
            &terminal_snapshot,
            CoreEvent::StreamFinished {
                conversation_id: conv_id,
                message_id: asst_id,
                status: MessageStatus::Complete,
                usage: None,
                latency: None,
                pricing: None,
            },
        )
    });

    std::thread::sleep(Duration::from_millis(30));
    assert!(
        event_rx.try_recv().is_err(),
        "StreamFinished must not be emitted before tree_cache is updated"
    );
    assert!(
        state.streams.try_lock().is_err(),
        "streams lock must still be held while awaiting tree_cache update"
    );

    drop(cache_guard);
    let emitted = handle.join().expect("join finalize thread");
    assert!(emitted);

    let ev = event_rx
        .try_recv()
        .expect("StreamFinished must be emitted once tree_cache is updated");
    assert!(matches!(
        ev,
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id && message_id == asst_id
    ));
    assert!(
        !state
            .streams
            .lock()
            .expect("lock streams")
            .active
            .contains_key(&conv_id),
        "active stream must be removed after finalization"
    );

    let (cached_tree, _epoch) = state.take_cached_tree(conv_id);
    let cached_msg = cached_tree
        .expect("tree must remain cached")
        .get(asst_id)
        .expect("assistant message in cache")
        .clone();
    assert_eq!(cached_msg.status, MessageStatus::Complete);
    assert_eq!(cached_msg.content, "Final complete answer");

    // Suppressed finalization must remove active stream, skip cache update, and emit nothing.
    let mut suppressed_tree = ConversationTree::new(Conversation::new("Suppressed"));
    let sup_conv_id = suppressed_tree.conversation().id;
    let sup_asst = Message::assistant(
        sup_conv_id,
        None,
        ProviderKind::OpenAiCompatible,
        "gpt-4.1",
        "",
        MessageStatus::Streaming,
    );
    let sup_asst_id = suppressed_tree
        .insert_message(sup_asst.clone())
        .expect("insert suppressed assistant");
    state.cache_tree(suppressed_tree);

    let sup_flag = Arc::new(AtomicBool::new(true));
    let (done_tx2, _done_rx2) = watch::channel(false);
    state.register_conversation_stream(
        sup_conv_id,
        &sup_asst,
        CancellationToken::new(),
        done_tx2,
        Arc::clone(&sup_flag),
        Arc::new(AsyncMutex::new(())),
    );
    let mut sup_terminal = sup_asst;
    sup_terminal.status = MessageStatus::Complete;
    sup_terminal.content = "Should not be cached".into();
    let sup_emitted = state.finalize_stream_and_emit(
        sup_conv_id,
        sup_asst_id,
        &sup_flag,
        &sup_terminal,
        CoreEvent::StreamFinished {
            conversation_id: sup_conv_id,
            message_id: sup_asst_id,
            status: MessageStatus::Complete,
            usage: None,
            latency: None,
            pricing: None,
        },
    );
    assert!(!sup_emitted);
    assert!(event_rx.try_recv().is_err());
    assert!(
        !state
            .streams
            .lock()
            .expect("lock streams")
            .active
            .contains_key(&sup_conv_id)
    );
    let (sup_cached, _) = state.take_cached_tree(sup_conv_id);
    assert_eq!(
        sup_cached
            .expect("suppressed tree present")
            .get(sup_asst_id)
            .expect("msg present")
            .status,
        MessageStatus::Streaming
    );
}

#[tokio::test]
async fn create_and_fork_conversation_respect_tree_cache_epoch_guards() {
    let (state, _event_rx) = test_engine_state();
    let folder = Folder::new("Temp Folder", 0);
    let folder_id = folder.id;
    state.store.create_folder(&folder).expect("create folder");

    let preset = AssistantPreset {
        id: PresetId::new(),
        name: "Temp Preset".into(),
        description: String::new(),
        icon: "sparkles".into(),
        system_prompt: "You are helpful.".into(),
        default_provider: None,
        default_instance: None,
        default_model: None,
        default_params: ModelParams::default(),
        enabled_mcp_servers: Vec::new(),
        fallback: Vec::new(),
        hotkey_slot: None,
    };
    let preset_id = preset.id;
    state.store.upsert_preset(&preset).expect("upsert preset");

    // 1. Fresh epoch: handle_create_conversation caches the created tree.
    let mut conv = Conversation::new("Fresh Create");
    conv.folder_id = Some(folder_id);
    conv.preset_id = Some(preset_id);
    let conv_id = conv.id;
    handle_create_conversation(&state, None, conv, None).await;
    let cached = state
        .cached_tree_clone(conv_id)
        .expect("fresh create should populate tree_cache");
    assert_eq!(cached.conversation().folder_id, Some(folder_id));
    assert_eq!(cached.conversation().preset_id, Some(preset_id));

    // 2. Stale epoch (concurrent DeleteFolder): cache_tree_if_fresh refuses stale insert.
    let epoch_before_folder_delete = state.tree_cache_epoch();
    state.clear_cached_folder(folder_id);
    let mut stale_created = Conversation::new("Stale Create");
    stale_created.folder_id = Some(folder_id);
    let stale_created_id = stale_created.id;
    state.cache_tree_if_fresh(
        ConversationTree::new(stale_created),
        epoch_before_folder_delete,
    );
    assert!(
        state.cached_tree_clone(stale_created_id).is_none(),
        "stale created tree with deleted folder_id must not enter tree_cache"
    );

    // 3. Stale epoch (concurrent DeletePreset): cache_tree_if_fresh refuses stale fork insert.
    let epoch_before_preset_delete = state.tree_cache_epoch();
    state.note_deleted_preset();
    let mut stale_forked = Conversation::new("Stale Fork");
    stale_forked.preset_id = Some(preset_id);
    let stale_forked_id = stale_forked.id;
    state.cache_tree_if_fresh(
        ConversationTree::new(stale_forked),
        epoch_before_preset_delete,
    );
    assert!(
        state.cached_tree_clone(stale_forked_id).is_none(),
        "stale forked tree with deleted preset_id must not enter tree_cache"
    );

    // 4. Fresh epoch: handle_fork_conversation caches the forked tree.
    let mut src_conv = Conversation::new("Source Chat");
    src_conv.folder_id = Some(folder_id);
    let src_id = src_conv.id;
    let mut src_tree = ConversationTree::new(src_conv);
    let u_id = src_tree
        .insert_message(Message::user(src_id, None, "Pivot"))
        .expect("insert pivot");
    state.store.save_tree(&src_tree).expect("save source tree");
    state.cache_tree(src_tree);

    handle_fork_conversation(&state, None, src_id, u_id, Some("Forked Chat".into())).await;
    let forked_id = state
        .store
        .list_conversations()
        .expect("list convs")
        .into_iter()
        .find(|c| c.title == "Forked Chat")
        .expect("forked conversation persisted")
        .id;
    assert!(
        state.cached_tree_clone(forked_id).is_some(),
        "fresh fork should populate tree_cache"
    );
}

#[test]
fn registry_snapshot_reports_live_entries_and_caps_retained_ones() {
    let (state, _event_rx) = test_engine_state();
    assert_eq!(
        state.registry_snapshot(0),
        EngineRegistrySnapshot::default(),
        "a fresh engine must hold no registry entries"
    );

    // Finish one stream in more conversations than either registry may retain.
    for index in 0..MAX_TERMINAL_SNAPSHOTS + 8 {
        let conversation = Conversation::new(format!("Snapshot {index}"));
        let conversation_id = conversation.id;
        state.cache_tree(ConversationTree::new(conversation));
        let message = Message::assistant(
            conversation_id,
            None,
            ProviderKind::OpenAiCompatible,
            "mock-model",
            "done",
            MessageStatus::Complete,
        );
        let suppress_events = Arc::new(AtomicBool::new(false));
        let (done_tx, _done_rx) = watch::channel(false);
        state.register_conversation_stream(
            conversation_id,
            &message,
            CancellationToken::new(),
            done_tx,
            Arc::clone(&suppress_events),
            Arc::new(AsyncMutex::new(())),
        );
        let streaming = state.registry_snapshot(0);
        assert_eq!(streaming.active_streams, 1);
        assert!(!streaming.is_quiescent());

        assert!(state.finalize_stream_and_emit(
            conversation_id,
            message.id,
            &suppress_events,
            &message,
            CoreEvent::StreamFinished {
                conversation_id,
                message_id: message.id,
                status: MessageStatus::Complete,
                usage: None,
                latency: None,
                pricing: None,
            },
        ));
    }

    let settled = state.registry_snapshot(0);
    assert!(settled.is_quiescent());
    assert_eq!(settled.terminal_snapshots, MAX_TERMINAL_SNAPSHOTS);
    assert_eq!(settled.cached_trees, MAX_CACHED_TREES);
    // Not capped by the engine: every conversation written to keeps one entry.
    assert_eq!(settled.tree_versions, MAX_TERMINAL_SNAPSHOTS + 8);
}

#[tokio::test]
async fn default_external_config_import_resolves_the_path_from_the_environment() {
    let (state, mut event_rx) = test_engine_state();
    let home = tempfile::tempdir().expect("temp home");
    let cursor_dir = home.path().join(".cursor");
    std::fs::create_dir(&cursor_dir).expect("create .cursor");
    std::fs::write(
        cursor_dir.join("mcp.json"),
        r#"{"mcpServers": {"files": {"command": "npx", "args": ["-y", "mcp-files"]}}}"#,
    )
    .expect("write mcp.json");

    handle_import_default_external_config(&state, ExternalAppKind::Cursor, |name| {
        matches!(name, "HOME" | "USERPROFILE").then(|| home.path().as_os_str().to_owned())
    })
    .await;

    let imported = std::iter::from_fn(|| event_rx.try_recv().ok()).find_map(|event| match event {
        CoreEvent::ExternalConfigImported {
            source_app,
            mcp_servers_imported,
            ..
        } => Some((source_app, mcp_servers_imported)),
        _ => None,
    });
    assert_eq!(imported, Some(("Cursor".to_owned(), 1)));
}

/// Flatpak replaces `XDG_CONFIG_HOME`, so the user's own value must come from the variable in
/// which Flatpak keeps it.
#[tokio::test]
async fn default_external_config_import_ignores_the_config_folder_of_the_flatpak_414() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let (mut state, mut event_rx) = test_engine_state();
    let sandbox = tempfile::tempdir().expect("sandbox folder");
    let host = tempfile::tempdir().expect("host folder");
    for (dir, server) in [(&sandbox, "wrong"), (&host, "right")] {
        let config_dir = dir.path().join("Claude");
        std::fs::create_dir(&config_dir).expect("create config folder");
        std::fs::write(
            config_dir.join("claude_desktop_config.json"),
            format!(r#"{{"mcpServers": {{"{server}": {{"command": "npx"}}}}}}"#),
        )
        .expect("write config");
    }
    Arc::get_mut(&mut state)
        .expect("state is not shared yet")
        .config
        .flatpak_sandbox = true;

    handle_import_default_external_config(
        &state,
        ExternalAppKind::ClaudeDesktop,
        |name| match name {
            "XDG_CONFIG_HOME" => Some(sandbox.path().as_os_str().to_owned()),
            "HOST_XDG_CONFIG_HOME" => Some(host.path().as_os_str().to_owned()),
            _ => None,
        },
    )
    .await;

    let imported = std::iter::from_fn(|| event_rx.try_recv().ok())
        .any(|event| matches!(event, CoreEvent::ExternalConfigImported { .. }));
    assert!(imported);
    let names: Vec<_> = state
        .store
        .list_mcp_servers()
        .expect("list servers")
        .into_iter()
        .map(|server| server.name)
        .collect();
    assert_eq!(names, ["right"]);
}

/// Inside the Flatpak, a write to a typed or default path succeeds but only reaches a temporary
/// folder of the sandbox. Shale must refuse it and must never report success.
#[tokio::test]
async fn flatpak_exports_only_to_a_destination_from_the_dialog_414() {
    let (mut state, mut event_rx) = test_engine_state();
    let folder = tempfile::tempdir().expect("export folder");
    let config = &mut Arc::get_mut(&mut state)
        .expect("state is not shared yet")
        .config;
    config.flatpak_sandbox = true;
    config.export_dir_override = Some(folder.path().to_path_buf());

    let conversation = Conversation::new("Notes");
    let id = conversation.id;
    state
        .store
        .save_tree(&ConversationTree::new(conversation))
        .expect("save tree");

    let mut next_message = async || {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
                .await
                .expect("answer in time")
                .expect("event");
            if let CoreEvent::Notification { title, message, .. } = event {
                break (title, message);
            }
        }
    };
    let typed = folder.path().join("typed.md").display().to_string();
    let portal = PathBuf::from("/run/user/1000/doc/1a2b3c/notes.md");
    let picked = |path: PathBuf, permission| ExportDestination::Picked {
        path,
        permission,
        window_id: WindowId::new(),
    };
    for (destination, hint) in [
        (ExportDestination::Requested(String::new()), "Browse…"),
        (ExportDestination::Requested("Notes.md".into()), "Browse…"),
        (ExportDestination::Requested(typed), "Browse…"),
        // The portal would take a second name and later delete the file.
        (picked(portal, SavePermission::KeepBoth), "another name"),
    ] {
        wait_until_export_is_idle(&state).await;
        dispatch_export_conversation(&state, id, ExportFormat::Markdown, destination);
        let (title, message) = next_message().await;
        assert_eq!(title, "Export Failed", "{message}");
        assert!(message.contains(hint), "{message}");
    }

    dispatch_export_artifact(&state, "main.py".into(), "print(1)".into());
    let (title, message) = next_message().await;
    assert_eq!(title, "Artifact Save Failed", "{message}");
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);

    // The path from the dialog is the only one that works.
    wait_until_export_is_idle(&state).await;
    let chosen = folder.path().join("chosen.md");
    dispatch_export_conversation(
        &state,
        id,
        ExportFormat::Markdown,
        picked(chosen.clone(), SavePermission::CreateOnly),
    );
    let (title, message) = next_message().await;
    assert_eq!(title, "Export Complete", "{message}");
    assert!(chosen.is_file());
}

/// The engine reports an export just before it accepts the next one for the same thread.
async fn wait_until_export_is_idle(state: &EngineState) {
    while state.active_background_task_count.load(Ordering::Acquire) > 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test]
async fn default_external_config_import_warns_when_no_home_is_known() {
    let (state, mut event_rx) = test_engine_state();

    handle_import_default_external_config(&state, ExternalAppKind::ClaudeDesktop, |_| None).await;

    match event_rx.try_recv().expect("warning notification") {
        CoreEvent::Notification { level, title, .. } => {
            assert_eq!(level, NotificationLevel::Warning);
            assert_eq!(title, "Home directory unavailable");
        }
        other => panic!("expected Notification, got {other:?}"),
    }
    assert!(
        event_rx.try_recv().is_err(),
        "no import should be attempted"
    );
}

#[tokio::test]
async fn prompt_template_handlers_persist_and_emit_events() {
    let (state, mut event_rx) = test_engine_state();

    let custom = PromptTemplate::new(
        "/release",
        "Release Notes",
        "Summarize changes for {{version|default=v1.0}} on {{date}}.",
    );
    handle_save_prompt_template(&state, custom).await;

    let ev = event_rx.recv().await.expect("PromptTemplatesUpdated");
    match ev {
        CoreEvent::PromptTemplatesUpdated { templates } => {
            assert!(templates.iter().any(|t| t.command == "/release"));
        }
        other => panic!("expected PromptTemplatesUpdated, got {other:?}"),
    }

    handle_record_prompt_template_use(&state, "/release".into()).await;
    let ev = event_rx
        .recv()
        .await
        .expect("PromptTemplatesUpdated after use");
    match ev {
        CoreEvent::PromptTemplatesUpdated { templates } => {
            let rel = templates
                .iter()
                .find(|t| t.command == "/release")
                .expect("/release present");
            assert_eq!(rel.use_count, 1);
        }
        other => panic!("expected PromptTemplatesUpdated, got {other:?}"),
    }

    handle_delete_prompt_template(&state, "/release".into()).await;
    let ev = event_rx
        .recv()
        .await
        .expect("PromptTemplatesUpdated after delete");
    match ev {
        CoreEvent::PromptTemplatesUpdated { templates } => {
            assert!(templates.iter().all(|t| t.command != "/release"));
        }
        other => panic!("expected PromptTemplatesUpdated, got {other:?}"),
    }
}

#[tokio::test]
async fn restore_builtin_prompt_templates_restores_missing_and_reports_collisions() {
    let (state, mut event_rx) = test_engine_state();

    handle_delete_prompt_template(&state, "/explain".into()).await;
    let _ = event_rx.recv().await.expect("delete /explain");
    handle_delete_prompt_template(&state, "/commit".into()).await;
    let _ = event_rx.recv().await.expect("delete /commit");

    let custom_commit = PromptTemplate::new("/commit", "My Commit", "Custom commit body.");
    handle_save_prompt_template(&state, custom_commit).await;
    let _ = event_rx.recv().await.expect("save custom /commit");

    let custom_note = PromptTemplate::new("/my-note", "My Note", "Keep custom note.");
    handle_save_prompt_template(&state, custom_note).await;
    let _ = event_rx.recv().await.expect("save custom /my-note");

    let mut edited_review = state.store.get_prompt_template("/review").expect("review");
    edited_review.body = "Edited review body.".into();
    handle_save_prompt_template(&state, edited_review).await;
    let _ = event_rx.recv().await.expect("save edited /review");

    // Restores missing /explain with is_builtin = true, leaves edited /review and custom
    // templates intact, and warns that /commit collided with a custom template.
    handle_restore_builtin_prompt_templates(&state).await;
    match event_rx.recv().await.expect("PromptTemplatesUpdated") {
        CoreEvent::PromptTemplatesUpdated { templates } => {
            let explain = templates
                .iter()
                .find(|t| t.command == "/explain")
                .expect("/explain restored");
            assert_eq!(explain.id, "builtin:explain");
            assert!(explain.is_builtin);
            let commit = templates
                .iter()
                .find(|t| t.command == "/commit")
                .expect("custom /commit preserved");
            assert_eq!(commit.body, "Custom commit body.");
            let note = templates
                .iter()
                .find(|t| t.command == "/my-note")
                .expect("custom /my-note preserved");
            assert_eq!(note.body, "Keep custom note.");
            let review = templates
                .iter()
                .find(|t| t.command == "/review")
                .expect("edited /review preserved");
            assert_eq!(review.body, "Edited review body.");
        }
        other => panic!("expected PromptTemplatesUpdated, got {other:?}"),
    }
    match event_rx.recv().await.expect("restore warning notification") {
        CoreEvent::Notification {
            level,
            title,
            message,
        } => {
            assert_eq!(level, NotificationLevel::Warning);
            assert_eq!(title, "Built-in Prompts");
            assert!(message.contains("Restored 1 built-in prompt."), "{message}");
            assert!(message.contains("/commit"), "{message}");
        }
        other => panic!("expected Notification, got {other:?}"),
    }

    // Removing the colliding custom template allows restoring /commit cleanly, and a repeat
    // restore reports nothing missing.
    handle_delete_prompt_template(&state, "/commit".into()).await;
    let _ = event_rx.recv().await.expect("delete custom /commit");

    handle_restore_builtin_prompt_templates(&state).await;
    match event_rx.recv().await.expect("PromptTemplatesUpdated") {
        CoreEvent::PromptTemplatesUpdated { templates } => {
            let commit = templates
                .iter()
                .find(|t| t.command == "/commit")
                .expect("/commit restored");
            assert_eq!(commit.id, "builtin:commit");
            assert!(commit.is_builtin);
        }
        other => panic!("expected PromptTemplatesUpdated, got {other:?}"),
    }
    match event_rx.recv().await.expect("restore success notification") {
        CoreEvent::Notification { level, message, .. } => {
            assert_eq!(level, NotificationLevel::Success);
            assert_eq!(message, "Restored 1 built-in prompt.");
        }
        other => panic!("expected Notification, got {other:?}"),
    }

    handle_restore_builtin_prompt_templates(&state).await;
    let _ = event_rx.recv().await.expect("PromptTemplatesUpdated");
    match event_rx.recv().await.expect("noop restore notification") {
        CoreEvent::Notification { level, message, .. } => {
            assert_eq!(level, NotificationLevel::Success);
            assert_eq!(message, "No built-in prompts were missing.");
        }
        other => panic!("expected Notification, got {other:?}"),
    }
}

fn make_sized_tree(
    title: &str,
    payload_bytes: usize,
) -> (ConversationId, shale_core::MessageId, ConversationTree) {
    let conv = Conversation::new(title);
    let cid = conv.id;
    let mut tree = ConversationTree::new(conv);
    let msg = Message::assistant(
        cid,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "x".repeat(payload_bytes),
        MessageStatus::Complete,
    );
    let mid = msg.id;
    tree.insert_message(msg).expect("insert message");
    (cid, mid, tree)
}

#[test]
fn tree_cache_enforces_byte_budget_and_evicts_cold_large_trees() {
    // Allow up to 8 small entries, but cap total estimated bytes to 256 KiB.
    let budget = 256 * 1024;
    let mut cache = TreeCache::new(8, budget);

    // Insert 4 trees of ~100 KiB each: total would be ~400 KiB > 256 KiB,
    // so only the 2 most recent (~200 KiB) should remain resident.
    let mut ids = Vec::new();
    for idx in 0..4 {
        let (cid, _, tree) = make_sized_tree(&format!("Chat {idx}"), 100 * 1024);
        cache.insert(tree);
        ids.push(cid);
        assert!(
            cache.total_bytes() <= budget,
            "tree cache exceeded byte budget after insert {idx}: {} > {budget}",
            cache.total_bytes()
        );
    }
    assert_eq!(cache.tree_count(), 2);
    assert!(!cache.contains(ids[0]));
    assert!(!cache.contains(ids[1]));
    assert!(cache.contains(ids[2]));
    assert!(cache.contains(ids[3]));

    // Touching ids[2] makes it MRU; inserting a huge 350 KiB tree keeps only the
    // newly active huge tree so in-conversation actions still hit cache.
    assert!(cache.get_cloned(ids[2]).is_some());
    let (huge_id, _, huge_tree) = make_sized_tree("Huge Chat", 350 * 1024);
    cache.insert(huge_tree);
    assert_eq!(cache.tree_count(), 1);
    assert!(cache.contains(huge_id));

    // Switching away to a small conversation immediately evicts the oversized inactive tree.
    let (small_id, small_mid, small_tree) = make_sized_tree("Small Chat", 4 * 1024);
    cache.insert(small_tree);
    assert_eq!(cache.tree_count(), 1);
    assert!(cache.contains(small_id));
    assert!(!cache.contains(huge_id));
    assert!(cache.total_bytes() <= budget);

    // Streaming appends that grow an active tree past the budget evict older cold entries.
    let (cold_id, _, cold_tree) = make_sized_tree("Cold Chat", 180 * 1024);
    cache.insert(cold_tree);
    assert_eq!(cache.tree_count(), 2);
    cache.append_message_content(small_id, small_mid, &"y".repeat(120 * 1024), None);
    assert_eq!(cache.tree_count(), 1);
    assert!(cache.contains(small_id));
    assert!(!cache.contains(cold_id));
    assert!(cache.total_bytes() <= budget);
}

/// A prompt with two answers, persisted and cached; the second answer is the active leaf.
fn seed_two_answers(state: &Arc<EngineState>) -> (ConversationId, MessageId, [MessageId; 2]) {
    let mut tree = ConversationTree::new(Conversation::new("Delete message"));
    let conv_id = tree.conversation().id;
    let prompt_id = tree
        .insert_message(Message::user(conv_id, None, "Prompt"))
        .expect("insert prompt");
    let answers = ["first answer", "second answer"].map(|text| {
        let mut answer = Message::assistant(
            conv_id,
            Some(prompt_id),
            ProviderKind::OpenAi,
            "gpt-4o",
            text,
            MessageStatus::Complete,
        );
        answer.usage = Some(TokenUsage {
            input_tokens: 1_000,
            output_tokens: 500,
            ..TokenUsage::default()
        });
        tree.insert_message(answer).expect("insert answer")
    });
    state.store.save_tree(&tree).expect("save tree");
    state.cache_tree(tree);
    (conv_id, prompt_id, answers)
}

fn register_test_stream(state: &Arc<EngineState>, conv_id: ConversationId, msg_id: MessageId) {
    let (done_tx, _done_rx) = watch::channel(false);
    let message = state.store.get_message(msg_id).expect("stored message");
    state.register_conversation_stream(
        conv_id,
        &message,
        CancellationToken::new(),
        done_tx,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AsyncMutex::new(())),
    );
}

#[tokio::test]
async fn delete_message_repairs_the_leaf_and_refreshes_the_summary() {
    let (state, mut event_rx) = test_engine_state();
    let (conv_id, prompt_id, [first, second]) = seed_two_answers(&state);
    state.emit_cost_summary().await;
    while event_rx.try_recv().is_ok() {}

    handle_delete_message(&state, conv_id, second).await;

    assert_eq!(
        event_rx.try_recv().expect("deletion event"),
        CoreEvent::MessageDeleted {
            conversation_id: conv_id,
            message_id: second,
            active_leaf: Some(first),
        }
    );
    match event_rx.try_recv().expect("summary event") {
        CoreEvent::ConversationSummaryUpdated { summary } => {
            assert_eq!(summary.message_count, 2);
            assert_eq!(summary.preview.as_deref(), Some("first answer"));
        }
        other => panic!("expected sidebar summary, got {other:?}"),
    }
    assert!(event_rx.try_recv().is_err(), "the spend stays");

    let cached = state.cached_tree_clone(conv_id).expect("still cached");
    let stored = state.store.load_tree(conv_id).expect("load tree");
    for tree in [&cached, &stored] {
        assert_eq!(tree.len(), 2);
        assert!(tree.get(second).is_none());
        assert_eq!(tree.conversation().active_leaf, Some(first));
    }

    // Without a cached tree the subtree is resolved from SQLite.
    state.invalidate_cached_tree(conv_id);
    handle_delete_message(&state, conv_id, prompt_id).await;
    assert!(state.store.load_tree(conv_id).expect("load").is_empty());
}

#[tokio::test]
async fn delete_message_is_refused_only_while_its_own_subtree_streams() {
    let (state, mut event_rx) = test_engine_state();
    let (conv_id, prompt_id, [first, second]) = seed_two_answers(&state);
    register_test_stream(&state, conv_id, second);

    // The streaming answer and its ancestor are both protected.
    for target in [second, prompt_id] {
        handle_delete_message(&state, conv_id, target).await;
        assert!(matches!(
            event_rx.try_recv(),
            Ok(CoreEvent::Notification {
                level: NotificationLevel::Warning,
                ..
            })
        ));
        assert_eq!(
            event_rx.try_recv().expect("the UI is told the outcome"),
            CoreEvent::MessageDeleteFailed {
                conversation_id: conv_id,
                message_id: target,
            }
        );
        assert!(event_rx.try_recv().is_err());
    }
    assert_eq!(state.store.load_tree(conv_id).expect("load").len(), 3);
    assert_eq!(state.cached_tree_clone(conv_id).expect("cached").len(), 3);

    // A sibling branch can go, and the stream keeps its cached message and the active leaf.
    handle_delete_message(&state, conv_id, first).await;
    assert_eq!(
        event_rx.try_recv().expect("deletion event"),
        CoreEvent::MessageDeleted {
            conversation_id: conv_id,
            message_id: first,
            active_leaf: Some(second),
        }
    );
    assert_eq!(state.active_stream_message_id(conv_id), Some(second));
    let cached = state.cached_tree_clone(conv_id).expect("cached");
    assert_eq!(cached.len(), 2);
    assert!(cached.get(second).is_some());
}

#[tokio::test]
async fn deleting_from_an_uncached_conversation_outdates_trees_read_before() {
    let (state, _event_rx) = test_engine_state();
    let (conv_id, _, [_, second]) = seed_two_answers(&state);
    state.invalidate_cached_tree(conv_id);
    let stamp = state.tree_cache_stamp(conv_id);
    let read_before = state.store.load_tree(conv_id).expect("load tree");

    handle_delete_message(&state, conv_id, second).await;
    state.cache_loaded_tree_if_fresh(read_before, stamp);

    assert!(
        state.cached_tree_clone(conv_id).is_none(),
        "a tree that still holds the deleted message must not be cached"
    );
}

#[tokio::test]
async fn a_message_sent_during_a_deletion_replies_to_the_surviving_branch() {
    let (state, mut event_rx) = test_engine_state();
    let (conv_id, _, [first, second]) = seed_two_answers(&state);
    // Both commands wait on the conversation's lane, in the order the user gave them.
    let (deleting, sending) = (Arc::clone(&state), Arc::clone(&state));
    state.enqueue_conversation_task(conv_id, async move {
        handle_delete_message(&deleting, conv_id, second).await;
    });
    state.enqueue_conversation_task(conv_id, async move {
        let request = SendMessageParams {
            send_id: 0,
            conversation_id: conv_id,
            parent_id: None,
            content: "My next question".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            tool_scope: sending.request_tool_scope(shale_core::ActivePreset::None),
        };
        handle_send_message(&sending, request).await;
    });

    let added = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let CoreEvent::MessageAdded { message, .. } =
                event_rx.recv().await.expect("engine event")
            {
                break message;
            }
        }
    })
    .await
    .expect("the message must be stored");
    assert_eq!(added.content, "My next question");
    assert_eq!(added.parent_id, Some(first));
}

const SECRET_PROMPT: &str = "sk-zebra1234567890credential";

/// A conversation titled `title` with a secret prompt, its answer, and a second root prompt.
fn seed_secret_prompt(
    state: &Arc<EngineState>,
    title: &str,
) -> (ConversationId, MessageId, MessageId, MessageId) {
    let mut tree = ConversationTree::new(Conversation::new(title));
    let conv_id = tree.conversation().id;
    let other = tree
        .insert_message(Message::user(conv_id, None, "Plan a garden"))
        .expect("insert other prompt");
    let secret = tree
        .insert_message(Message::user(conv_id, None, SECRET_PROMPT))
        .expect("insert secret prompt");
    let answer = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(secret),
            ProviderKind::OpenAi,
            "gpt-4o",
            "Revoke that key.",
            MessageStatus::Complete,
        ))
        .expect("insert answer");
    state.store.save_tree(&tree).expect("save tree");
    state.cache_tree(tree);
    (conv_id, secret, answer, other)
}

fn stored_title(state: &Arc<EngineState>, conv_id: ConversationId) -> String {
    let conversation = state.store.get_conversation(conv_id).expect("stored");
    if let Some(cached) = state.cached_tree_clone(conv_id) {
        assert_eq!(cached.conversation().title, conversation.title);
    }
    conversation.title
}

#[tokio::test]
async fn deleting_the_prompt_behind_an_automatic_title_replaces_the_title() {
    let (state, mut event_rx) = test_engine_state();
    // Both ways a title is derived from a first prompt, without a recorded origin.
    for title in [
        derive_conversation_title(SECRET_PROMPT).expect("derived title"),
        shale_core::generate_auto_title(SECRET_PROMPT),
    ] {
        let (conv_id, secret, answer, other) = seed_secret_prompt(&state, &title);
        // The answer was not the source, so the title stays.
        handle_delete_message(&state, conv_id, answer).await;
        assert_eq!(stored_title(&state, conv_id), title);

        while event_rx.try_recv().is_ok() {}
        // The totals of the ratings are counted on another task and can come at any time.
        let mut next_event = || loop {
            match event_rx.try_recv() {
                Ok(CoreEvent::RatingSummaryUpdated { .. }) => {}
                other => return other,
            }
        };
        handle_delete_message(&state, conv_id, secret).await;
        assert_eq!(stored_title(&state, conv_id), "Plan a garden");
        assert!(matches!(next_event(), Ok(CoreEvent::MessageDeleted { .. })));
        match next_event().expect("title event") {
            CoreEvent::ConversationUpdated { conversation } => {
                assert_eq!(conversation.title, "Plan a garden");
                assert_eq!(conversation.active_leaf, Some(other));
            }
            other => panic!("expected the new title, got {other:?}"),
        }

        // The replacement is automatic too, and an empty conversation has no title.
        handle_delete_message(&state, conv_id, other).await;
        assert_eq!(stored_title(&state, conv_id), "New Chat");
    }
}

#[tokio::test]
async fn deleting_the_prompt_of_an_imported_untitled_chat_replaces_its_title() {
    let (state, _event_rx) = test_engine_state();
    let export = r#"[{"uuid": "6f1d2c3b-0000-4000-8000-000000000001", "name": "",
        "created_at": "2025-01-01T00:00:00Z", "updated_at": "2025-01-01T00:00:00Z",
        "chat_messages": [{"uuid": "6f1d2c3b-0000-4000-8000-000000000002", "sender": "human",
            "text": "Is sk-zebra1234567890 still valid?",
            "created_at": "2025-01-01T00:00:00Z"}]}]"#;
    state
        .store
        .import_auto(export, shale_store::ImportOptions::default())
        .expect("import");
    let imported = state.store.list_conversations().expect("list").remove(0);
    assert_eq!(imported.title, "Is sk-zebra1234567890 still valid?");
    let tree = state.store.load_tree(imported.id).expect("load");
    let prompt = tree.all_messages().next().expect("prompt").id;

    handle_delete_message(&state, imported.id, prompt).await;
    assert_eq!(stored_title(&state, imported.id), "New Chat");
}

#[tokio::test]
async fn a_message_deletion_is_announced_until_it_is_answered() {
    let (state, mut event_rx) = test_engine_state();
    let (conv_id, _, [first, second]) = seed_two_answers(&state);
    let pending = |message_id| CoreEvent::MessageDeletePending {
        conversation_id: conv_id,
        message_id,
    };
    dispatch_command(
        &state,
        WindowCommand {
            window_id: None,
            command: AppCommand::DeleteMessage {
                conversation_id: conv_id,
                message_id: second,
            },
        },
    );
    // The test runtime has one thread, so the deletion itself has not started yet. A window
    // that opens now, or has missed the announcement, asks for the state.
    assert_eq!(event_rx.try_recv().expect("announcement"), pending(second));
    state.resend_pending_message_deletions();
    assert_eq!(event_rx.try_recv().expect("repeated"), pending(second));

    let answer = tokio::time::timeout(Duration::from_secs(5), event_rx.recv());
    assert_eq!(
        answer.await.expect("answer in time").expect("answer"),
        CoreEvent::MessageDeleted {
            conversation_id: conv_id,
            message_id: second,
            active_leaf: Some(first),
        }
    );
    assert!(state.pending_message_deletions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_message_deletion_dropped_with_its_chat_is_no_longer_pending() {
    let (state, mut event_rx) = test_engine_state();
    let (conv_id, _, [_, second]) = seed_two_answers(&state);
    // A compaction parks the deletion, and deleting the chat drops what is parked.
    state.announce_message_deletion(conv_id, second);
    let other = (ConversationId::new(), MessageId::new());
    state.announce_message_deletion(other.0, other.1);

    super::conversations::handle_delete_conversation(&state, conv_id).await;
    while event_rx.try_recv().is_ok() {}
    state.resend_pending_message_deletions();
    assert_eq!(
        event_rx.try_recv().expect("the other chat still waits"),
        CoreEvent::MessageDeletePending {
            conversation_id: other.0,
            message_id: other.1,
        }
    );
    assert!(event_rx.try_recv().is_err());
}

#[tokio::test]
async fn a_late_model_written_title_never_replaces_a_title_typed_before_a_restart() {
    let (state, _event_rx) = test_engine_state();
    let (conv_id, _, answer, _) = seed_secret_prompt(&state, "New Chat");
    // Written to the store only: a restart forgets the in-memory rename marker.
    state
        .store
        .rename_conversation(conv_id, "My title")
        .expect("rename");
    state.invalidate_cached_tree(conv_id);
    persist_refined_title(
        &state,
        conv_id,
        "My title".into(),
        "Zebra Credential".into(),
        answer,
        0,
    )
    .await;
    assert_eq!(stored_title(&state, conv_id), "My title");
}

#[tokio::test]
async fn deleting_a_message_never_changes_a_title_the_user_typed() {
    let (state, _event_rx) = test_engine_state();
    // Even one that equals the automatic title, and also after a restart, which forgets the
    // in-memory rename marker that this test never sets.
    let (conv_id, secret, ..) = seed_secret_prompt(&state, SECRET_PROMPT);
    state
        .store
        .rename_conversation(conv_id, SECRET_PROMPT)
        .expect("rename");
    handle_delete_message(&state, conv_id, secret).await;
    assert_eq!(stored_title(&state, conv_id), SECRET_PROMPT);

    // An unrecorded title that no prompt explains may have been typed in an older version.
    let (conv_id, secret, ..) = seed_secret_prompt(&state, "Credential question");
    handle_delete_message(&state, conv_id, secret).await;
    assert_eq!(stored_title(&state, conv_id), "Credential question");
}

#[tokio::test]
async fn deleting_a_source_message_replaces_a_model_written_title_and_blocks_a_late_one() {
    let (state, _event_rx) = test_engine_state();
    let (conv_id, secret, answer, _) = seed_secret_prompt(&state, "New Chat");
    persist_refined_title(
        &state,
        conv_id,
        "New Chat".into(),
        "Zebra Credential".into(),
        answer,
        0,
    )
    .await;
    assert_eq!(stored_title(&state, conv_id), "Zebra Credential");

    // A fork inherits the origin, pointing at its own copy of the source.
    handle_fork_conversation(&state, None, conv_id, secret, None).await;
    let forked = state
        .store
        .list_conversations()
        .expect("list")
        .into_iter()
        .find(|c| c.id != conv_id)
        .expect("fork");
    assert_eq!(forked.title, "Zebra Credential (Fork)");
    let origin = state.store.conversation_title_origin(forked.id);
    let TitleOrigin::Message(copy) = origin.expect("origin") else {
        panic!("the fork lost the title origin");
    };
    handle_delete_message(&state, forked.id, copy).await;
    assert_eq!(stored_title(&state, forked.id), "New Chat");

    handle_delete_message(&state, conv_id, secret).await;
    assert_eq!(stored_title(&state, conv_id), "Plan a garden");
    // A title request that was still running when its source was deleted.
    persist_refined_title(
        &state,
        conv_id,
        "Plan a garden".into(),
        "Zebra Credential".into(),
        answer,
        0,
    )
    .await;
    assert_eq!(stored_title(&state, conv_id), "Plan a garden");
}

/// A stored blob with one value from a newer build next to settings worth keeping.
const PARTLY_UNREADABLE_PREFERENCES: &str = r#"{"is_dark":false,"monthly_budget_usd":500.0,"always_allow_tools":["s::t"],"active_provider":"some_future_provider"}"#;

fn dispatch_from_main_window(state: &Arc<EngineState>, command: AppCommand) {
    let window_id = None;
    dispatch_command(state, WindowCommand { window_id, command });
}

fn drain_events(rx: &mut crate::event_channel::CoreEventReceiver) -> Vec<CoreEvent> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn loaded_preferences(events: &[CoreEvent]) -> Option<&AppPreferences> {
    events.iter().rev().find_map(|ev| match ev {
        CoreEvent::PreferencesLoaded { preferences } => Some(preferences),
        _ => None,
    })
}

fn has_warning(events: &[CoreEvent], expected_title: &str) -> bool {
    events.iter().any(|ev| {
        matches!(ev, CoreEvent::Notification { level: NotificationLevel::Warning, title, .. }
            if title == expected_title)
    })
}

#[tokio::test]
async fn partly_unreadable_preferences_are_recovered_and_backed_up_before_replacement() {
    let (state, mut event_rx) = test_engine_state();
    let stored = |key: &str| state.store.get_setting(key).expect("read setting");
    state
        .store
        .set_setting(PREFERENCES_SETTING_KEY, PARTLY_UNREADABLE_PREFERENCES)
        .expect("seed preferences");

    assert!(load_preferences(&state).await);
    let events = drain_events(&mut event_rx);
    let mut prefs = loaded_preferences(&events).expect("loaded").clone();
    assert!((prefs.monthly_budget_usd - 500.0).abs() < 1e-9);
    assert_eq!(prefs.always_allow_tools, vec!["s::t"]);
    assert!(!prefs.is_dark);
    assert!(has_warning(&events, "Some Settings Could Not Be Read"));
    assert!((state.current_preferences().monthly_budget_usd - 500.0).abs() < 1e-9);

    // Loading alone changes nothing on disk.
    assert_eq!(
        stored(PREFERENCES_SETTING_KEY).as_deref(),
        Some(PARTLY_UNREADABLE_PREFERENCES)
    );
    assert_eq!(stored(UNREADABLE_PREFERENCES_BACKUP_KEY), None);

    // The first edit replaces the blob and keeps the original; the next one leaves it alone.
    for collapsed in [true, false] {
        prefs.sidebar_collapsed = collapsed;
        handle_save_preferences_snapshot(&state, prefs.clone(), true).await;
        let saved = read_preferences(&state.store).unwrap().expect("saved");
        assert!(saved.unreadable_fields.is_empty());
        assert_eq!(saved.preferences, prefs);
        assert_eq!(
            stored(UNREADABLE_PREFERENCES_BACKUP_KEY).as_deref(),
            Some(PARTLY_UNREADABLE_PREFERENCES)
        );
    }
}

#[tokio::test]
async fn tool_grant_update_keeps_other_settings_of_a_partly_unreadable_blob() {
    let (state, _event_rx) = test_engine_state();
    state
        .store
        .set_setting(PREFERENCES_SETTING_KEY, PARTLY_UNREADABLE_PREFERENCES)
        .expect("seed preferences");
    state
        .mcp
        .upsert_server(shale_core::McpServerConfig {
            id: "s".into(),
            name: "s".into(),
            transport: shale_core::McpTransport::Stdio {
                command: "unused".into(),
                args: Vec::new(),
                env: Default::default(),
            },
            enabled: false,
            tool_timeout_secs: None,
        })
        .await;

    handle_set_tool_always_allow(&state, "s".into(), "t".into(), false, None).await;

    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert!(saved.preferences.always_allow_tools.is_empty());
    assert!((saved.preferences.monthly_budget_usd - 500.0).abs() < 1e-9);
    assert_eq!(
        state
            .store
            .get_setting(UNREADABLE_PREFERENCES_BACKUP_KEY)
            .unwrap()
            .as_deref(),
        Some(PARTLY_UNREADABLE_PREFERENCES)
    );
}

#[tokio::test]
async fn preferences_are_not_overwritten_before_they_were_loaded() {
    let (state, mut event_rx) = test_engine_state();
    let original = AppPreferences {
        monthly_budget_usd: 500.0,
        always_allow_tools: vec!["s::t".into()],
        ..AppPreferences::default()
    };
    write_preferences(&state.store, &original).expect("seed preferences");

    // The UI toggled something while it still showed defaults.
    let from_defaults = AppPreferences {
        sidebar_collapsed: true,
        ..AppPreferences::default()
    };
    handle_save_preferences_snapshot(&state, from_defaults, false).await;
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert_eq!(saved.preferences, original);
    let events = drain_events(&mut event_rx);
    assert_eq!(loaded_preferences(&events), Some(&original));
    assert!(has_warning(&events, "Setting Not Saved"));
}

#[tokio::test]
async fn budget_update_before_the_load_edits_the_stored_preferences() {
    let (state, _event_rx) = test_engine_state();
    let original = AppPreferences {
        always_allow_tools: vec!["s::t".into()],
        ..AppPreferences::default()
    };
    write_preferences(&state.store, &original).expect("seed preferences");

    handle_update_monthly_budget(&state, 75.0, None, None).await;
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert_eq!(
        saved.preferences,
        AppPreferences {
            monthly_budget_usd: 75.0,
            ..original
        }
    );
}

/// Waits until the work queued on the Preferences lane so far is done.
async fn finish_preferences_lane(state: &Arc<EngineState>) {
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    state.enqueue_lane(LaneKey::Preferences, async move {
        let _ = done_tx.send(());
    });
    tokio::time::timeout(Duration::from_secs(10), done_rx)
        .await
        .expect("preferences lane is stuck")
        .expect("preferences lane dropped the task");
}

/// The budget controls send all three budget settings, so before the load two of them are
/// defaults that the user never chose.
#[tokio::test]
async fn budget_command_before_the_load_does_not_save_the_defaults_it_carries() {
    let (state, mut event_rx) = test_engine_state();
    let original = AppPreferences {
        monthly_budget_usd: 500.0,
        confirm_over_budget_send: true,
        ..AppPreferences::default()
    };
    write_preferences(&state.store, &original).expect("seed preferences");
    let update = || AppCommand::UpdateMonthlyBudget {
        monthly_budget_usd: 25.0,
        warning_pct: Some(90.0),
        confirm_over_budget: Some(false),
    };

    dispatch_from_main_window(&state, update());
    finish_preferences_lane(&state).await;
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert_eq!(saved.preferences, original);
    let events = drain_events(&mut event_rx);
    assert_eq!(loaded_preferences(&events), Some(&original));
    assert!(has_warning(&events, "Setting Not Saved"));

    // Now the windows know the stored values, so the same command is what the user means.
    dispatch_from_main_window(&state, update());
    finish_preferences_lane(&state).await;
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert!((saved.preferences.monthly_budget_usd - 25.0).abs() < 1e-9);
    assert!(!saved.preferences.confirm_over_budget_send);
}

#[tokio::test]
async fn preference_change_in_a_window_without_the_stored_settings_changes_only_itself() {
    let (state, mut event_rx) = test_engine_state();
    let original = AppPreferences {
        monthly_budget_usd: 500.0,
        confirm_over_budget_send: true,
        always_allow_tools: vec!["s::t".into()],
        ..AppPreferences::default()
    };
    write_preferences(&state.store, &original).expect("seed preferences");
    assert!(load_preferences(&state).await);

    // A second window opens and its sidebar is toggled before it is told the settings.
    let defaults = AppPreferences::default();
    dispatch_from_main_window(
        &state,
        AppCommand::SavePreferenceChanges {
            states: vec![
                defaults.clone(),
                AppPreferences {
                    sidebar_collapsed: !defaults.sidebar_collapsed,
                    ..defaults.clone()
                },
            ],
        },
    );
    dispatch_from_main_window(&state, AppCommand::SyncWindowState);
    finish_preferences_lane(&state).await;

    let expected = AppPreferences {
        sidebar_collapsed: !defaults.sidebar_collapsed,
        ..original
    };
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert_eq!(saved.preferences, expected);
    // The last settings the window hears of include the change.
    let events = drain_events(&mut event_rx);
    assert_eq!(loaded_preferences(&events), Some(&expected));
}

/// A change that was refused because the settings could not be read is saved when it is made
/// again, both in a window that never got the stored settings and in one that has them.
#[tokio::test]
async fn refused_preference_change_is_saved_when_it_is_repeated() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("settings.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Store::open(&db_path, Arc::clone(&secrets)).expect("store");
    let (state, mut event_rx) = test_engine_state_with_store(store, secrets);
    let with_budget = |monthly_budget_usd| AppPreferences {
        monthly_budget_usd,
        ..AppPreferences::default()
    };
    let original = AppPreferences {
        confirm_over_budget_send: true,
        ..with_budget(300.0)
    };
    write_preferences(&state.store, &original).expect("seed preferences");
    let database = rusqlite::Connection::open(&db_path).expect("second connection");
    let hide = "ALTER TABLE app_settings RENAME TO hidden_settings;";
    let restore = "ALTER TABLE hidden_settings RENAME TO app_settings;";
    let refused = |events: &[CoreEvent]| {
        has_warning(events, "Setting Not Saved")
            && events
                .iter()
                .any(|event| matches!(event, CoreEvent::PreferencesNotSaved))
    };

    // The settings cannot be read at startup, so the window shows defaults.
    database.execute_batch(hide).expect("hide settings");
    let change = || AppCommand::SavePreferenceChanges {
        states: vec![AppPreferences::default(), with_budget(500.0)],
    };
    dispatch_from_main_window(&state, change());
    finish_preferences_lane(&state).await;
    let events = drain_events(&mut event_rx);
    assert!(refused(&events));
    assert_eq!(loaded_preferences(&events), None);

    database.execute_batch(restore).expect("restore settings");
    dispatch_from_main_window(&state, change());
    finish_preferences_lane(&state).await;
    let expected = AppPreferences {
        monthly_budget_usd: 500.0,
        ..original
    };
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert_eq!(saved.preferences, expected);
    let events = drain_events(&mut event_rx);
    assert!(!refused(&events));
    assert_eq!(loaded_preferences(&events), Some(&expected));

    // Now the window has the stored settings, and they become unreadable again.
    let change = || AppCommand::UpdateMonthlyBudget {
        monthly_budget_usd: 600.0,
        warning_pct: None,
        confirm_over_budget: None,
    };
    database.execute_batch(hide).expect("hide settings");
    dispatch_from_main_window(&state, change());
    finish_preferences_lane(&state).await;
    let events = drain_events(&mut event_rx);
    assert!(refused(&events));
    // The window goes back to showing what is stored.
    assert_eq!(loaded_preferences(&events), Some(&expected));

    database.execute_batch(restore).expect("restore settings");
    dispatch_from_main_window(&state, change());
    finish_preferences_lane(&state).await;
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert!((saved.preferences.monthly_budget_usd - 600.0).abs() < 1e-9);
}

#[tokio::test]
async fn budget_change_does_not_restore_a_grant_revoked_since_the_load() {
    let (state, _event_rx) = test_engine_state();
    let original = AppPreferences {
        always_allow_tools: vec!["srv::danger_tool".into()],
        ..AppPreferences::default()
    };
    write_preferences(&state.store, &original).expect("seed preferences");
    assert!(load_preferences(&state).await);

    handle_set_tool_always_allow(&state, "srv".into(), "danger_tool".into(), false, None).await;
    assert!(state.current_preferences().always_allow_tools.is_empty());
    handle_update_monthly_budget(&state, 42.0, None, None).await;

    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert!(saved.preferences.always_allow_tools.is_empty());
    assert!((saved.preferences.monthly_budget_usd - 42.0).abs() < 1e-9);
}

/// While the settings cannot be read, nothing is saved, the user is told, and no window is
/// handed a grant that was just withdrawn. Once they can be read again, the row that still
/// lists the grant does not bring it back either.
#[tokio::test]
async fn unreadable_settings_storage_never_restores_a_revoked_grant() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("settings.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Store::open(&db_path, Arc::clone(&secrets)).expect("store");
    let (state, mut event_rx) = test_engine_state_with_store(store, secrets);
    let original = AppPreferences {
        always_allow_tools: vec!["srv::danger_tool".into()],
        ..AppPreferences::default()
    };
    write_preferences(&state.store, &original).expect("seed preferences");
    assert!(load_preferences(&state).await);
    drain_events(&mut event_rx);

    let database = rusqlite::Connection::open(&db_path).expect("second connection");
    database
        .execute_batch("ALTER TABLE app_settings RENAME TO hidden_settings;")
        .expect("hide settings");

    handle_set_tool_always_allow(&state, "srv".into(), "danger_tool".into(), false, None).await;
    let events = drain_events(&mut event_rx);
    let shown = loaded_preferences(&events).expect("windows are told");
    assert!(shown.always_allow_tools.is_empty());

    // A new window gets no settings instead of outdated ones.
    dispatch_from_main_window(&state, AppCommand::SyncWindowState);
    finish_preferences_lane(&state).await;
    let events = drain_events(&mut event_rx);
    assert_eq!(loaded_preferences(&events), None);
    assert!(events.iter().any(|ev| matches!(
        ev,
        CoreEvent::Notification { level: NotificationLevel::Error, title, .. }
            if title == "Storage Error"
    )));

    handle_update_monthly_budget(&state, 42.0, None, None).await;
    assert!(has_warning(
        &drain_events(&mut event_rx),
        "Setting Not Saved"
    ));

    database
        .execute_batch("ALTER TABLE hidden_settings RENAME TO app_settings;")
        .expect("restore settings");
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert_eq!(saved.preferences, original);

    handle_update_monthly_budget(&state, 43.0, None, None).await;
    let saved = read_preferences(&state.store).unwrap().expect("saved");
    assert!(saved.preferences.always_allow_tools.is_empty());
    assert!((saved.preferences.monthly_budget_usd - 43.0).abs() < 1e-9);
    assert!(state.mcp.always_allowed_canonical_keys().is_empty());
}

/// With no cached tree, a branch switch reads SQLite while a stream may be checkpointing. The
/// read must wait for that checkpoint, and must cache only persisted text so that the next
/// checkpoint appends to the right place.
#[tokio::test]
async fn switch_branch_on_cache_miss_waits_for_stream_checkpoint_and_caches_persisted_text() {
    let (state, mut event_rx) = test_engine_state();
    let conv = Conversation::new("Cache miss switch");
    let conv_id = conv.id;
    state.store.create_conversation(&conv).expect("create conv");
    let user = Message::user(conv_id, None, "Hello");
    state.store.insert_message(&user).expect("insert user");
    let reply = |status| {
        Message::assistant(
            conv_id,
            Some(user.id),
            ProviderKind::OpenAiCompatible,
            "gpt-4.1",
            "",
            status,
        )
    };
    let old = reply(MessageStatus::Complete);
    let live = reply(MessageStatus::Streaming);
    state.store.insert_message(&old).expect("insert old");
    state.store.insert_message(&live).expect("insert live");
    state
        .store
        .set_active_leaf(conv_id, Some(live.id))
        .expect("set leaf");

    let persist_lock = Arc::new(AsyncMutex::new(()));
    let cancel = CancellationToken::new();
    let (done_tx, _done_rx) = watch::channel(false);
    state.register_conversation_stream(
        conv_id,
        &live,
        cancel.clone(),
        done_tx,
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&persist_lock),
    );
    state.record_stream_delta_and_emit(conv_id, live.id, "saved".into(), None);

    // Start the switch in the middle of a checkpoint that has not reached SQLite yet.
    let checkpoint = persist_lock.lock().await;
    let switching_state = Arc::clone(&state);
    let switch = tokio::spawn(async move {
        handle_switch_branch(&switching_state, conv_id, live.id, -1).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !switch.is_finished(),
        "the switch must wait for the checkpoint"
    );
    state
        .store
        .append_message_content(live.id, "saved", None)
        .expect("checkpoint");
    state.mark_stream_persisted(conv_id, live.id, "saved".len(), 0);
    state.append_cached_message_content(conv_id, live.id, "saved", None);
    state.record_stream_delta_and_emit(conv_id, live.id, " buffered".into(), None);
    drop(checkpoint);
    switch.await.expect("switch task");

    assert!(!cancel.is_cancelled());
    let cached = state.cached_tree_clone(conv_id).expect("tree is cached");
    assert_eq!(cached.conversation().active_leaf, Some(old.id));
    assert_eq!(cached.get(live.id).expect("live").content, "saved");

    let emitted = std::iter::from_fn(|| event_rx.try_recv().ok())
        .find_map(|event| match event {
            CoreEvent::ConversationLoaded { tree } => Some(tree),
            _ => None,
        })
        .expect("ConversationLoaded emitted");
    assert_eq!(emitted.conversation().active_leaf, Some(old.id));
    assert_eq!(
        emitted.get(live.id).expect("live").content,
        "saved buffered"
    );
}

/// Continue starts a second run for the same message while the first one may still be
/// recording its cost. The first run's cleanup must leave the second one registered.
#[tokio::test]
async fn a_finished_run_does_not_unregister_the_run_that_continues_its_reply() {
    let (state, _event_rx) = test_engine_state();
    let conv_id = ConversationId::new();
    let mut reply = Message::assistant(
        conv_id,
        None,
        ProviderKind::OpenAiCompatible,
        "mock-model",
        "Half an ans",
        MessageStatus::EndedEarly(StopReason::OutputLimit),
    );
    let register = |message: &Message, cancel: &CancellationToken| {
        let suppress = Arc::new(AtomicBool::new(false));
        let persist_lock = Arc::new(AsyncMutex::new(()));
        let (done_tx, _) = watch::channel(false);
        let run = state.register_conversation_stream(
            conv_id,
            message,
            cancel.clone(),
            done_tx.clone(),
            Arc::clone(&suppress),
            Arc::clone(&persist_lock),
        );
        let guard = ActiveStreamGuard {
            state: Arc::clone(&state),
            conversation_id: conv_id,
            run,
            done_tx,
            initial_message: message.clone(),
            suppress_events: Arc::clone(&suppress),
            persist_lock,
        };
        (guard, suppress)
    };

    let (first_guard, suppress) = register(&reply, &CancellationToken::new());
    let emitted = state.finalize_stream_and_emit(
        conv_id,
        reply.id,
        &suppress,
        &reply,
        CoreEvent::StreamFinished {
            conversation_id: conv_id,
            message_id: reply.id,
            usage: None,
            latency: None,
            pricing: None,
            status: reply.status.clone(),
        },
    );
    assert!(emitted);
    assert!(state.terminal_message(conv_id, reply.id).is_some());

    reply.status = MessageStatus::Streaming;
    let second_cancel = CancellationToken::new();
    let (second_guard, _) = register(&reply, &second_cancel);
    // Settling from the first run's snapshot would drop what the second run adds.
    assert!(state.terminal_message(conv_id, reply.id).is_none());

    drop(first_guard);
    assert!(state.is_message_streaming(conv_id, reply.id));
    assert!(state.cancel_conversation_stream(conv_id, Some(reply.id)));
    assert!(second_cancel.is_cancelled());

    drop(second_guard);
    assert!(!state.is_message_streaming(conv_id, reply.id));
}

/// The money for a continuation is spent when it runs, not when the reply was started.
#[tokio::test]
async fn continuing_an_old_reply_counts_toward_the_current_30_days() {
    let (state, _event_rx) = test_engine_state();
    let usage = |output_tokens| TokenUsage {
        input_tokens: 1_000,
        output_tokens,
        ..TokenUsage::default()
    };
    let cost = |usage: &TokenUsage| {
        shale_core::estimate_cost_for_model(ProviderKind::OpenAi, "gpt-4o", usage)
            .expect("priced model")
    };
    let (first, added) = (usage(500), usage(300));

    // (age of the reply in days, requests and usage expected in the 30-day summary)
    for (age_days, requests, expected_usage) in [(40, 1, added), (1, 2, first + added)] {
        if let Ok(mut cache) = state.cost_cache.lock() {
            *cache = None;
        }
        state.emit_cost_summary().await;
        let mut reply = Message::assistant(
            ConversationId::new(),
            None,
            ProviderKind::OpenAi,
            "gpt-4o",
            "Half",
            MessageStatus::EndedEarly(StopReason::OutputLimit),
        );
        reply.created_at = chrono::Utc::now() - chrono::Duration::days(age_days);
        reply.usage = Some(first);
        if age_days < 30 {
            state
                .record_message_cost(&reply, RunUsage::WholeMessage)
                .await;
        }

        let progress = TurnProgress::new(Some(ResumedReply::capture(&reply)));
        reply.usage = Some(first + added);
        let counted = RunUsage::of(&progress, &reply, Some(added), 1);
        state.record_message_cost(&reply, counted).await;

        let cache = state.cost_cache.lock().expect("cost cache");
        let summary = &cache.as_ref().expect("cached costs").summaries[&CostPeriod::Last30Days];
        assert_eq!(summary.by_model.len(), 1);
        assert_eq!(summary.by_model[0].request_count, requests);
        assert_eq!(summary.by_model[0].usage, expected_usage);
        assert!((summary.total_cost_usd - cost(&expected_usage)).abs() < 1e-9);
    }
}

/// A message has one price for all of its usage, the ledger has one for each run.
#[test]
fn a_reply_continued_at_another_price_has_no_known_cost() {
    use shale_core::{ModelPricing, ReplyPricing};

    let compatible = ProviderKind::OpenAiCompatible;
    let usage = |output_tokens| TokenUsage {
        input_tokens: 1_000,
        output_tokens,
        ..TokenUsage::default()
    };
    let paid = Some(ReplyPricing::Rates(ModelPricing::new(2.0, 8.0)));
    let free = Some(ReplyPricing::Rates(ModelPricing::free()));
    let unknown = Some(ReplyPricing::Unknown);
    let mixed = Some(ReplyPricing::Unknown);
    // (price of the first part, of the run, of the whole message)
    for (first, run, whole) in [
        (paid, free, mixed),
        (free, paid, mixed),
        (unknown, free, mixed),
        (paid, paid, paid),
        (free, free, free),
        (None, None, None),
    ] {
        let mut reply = Message::assistant(
            ConversationId::new(),
            None,
            compatible,
            "some-model",
            "Half",
            MessageStatus::EndedEarly(StopReason::OutputLimit),
        );
        reply.usage = Some(usage(500));
        reply.pricing = first;
        let resume = |reply: &mut Message| {
            let mut progress = TurnProgress::new(Some(ResumedReply::capture(reply)));
            progress.set_run_pricing(reply, run, compatible, "some-model");
            progress
        };

        let mut continued = reply.clone();
        let progress = resume(&mut continued);
        progress.settle_usage(&mut continued, Some(usage(300)));
        assert_eq!(continued.pricing, whole, "{first:?} then {run:?}");
        assert_eq!(continued.usage, Some(usage(500) + usage(300)));
        let record = progress
            .usage_record(&continued, Some(usage(300)), 1)
            .expect("ledger entry");
        assert_eq!(record.pricing, run);

        // A run that used nothing does not change what the reply cost.
        let mut failed = reply.clone();
        resume(&mut failed).settle_usage(&mut failed, None);
        assert_eq!((failed.pricing, failed.usage), (first, reply.usage));
    }

    // A reply without a saved price has the one of its model name.
    let mut old = Message::assistant(
        ConversationId::new(),
        None,
        ProviderKind::OpenAi,
        "gpt-4o",
        "Half",
        MessageStatus::Cancelled,
    );
    old.usage = Some(usage(500));
    let same = shale_core::pricing_for_model_at(ProviderKind::OpenAi, "gpt-4o", old.created_at)
        .map(ReplyPricing::Rates);
    assert!(same.is_some());
    let mut progress = TurnProgress::new(Some(ResumedReply::capture(&old)));
    progress.set_run_pricing(&mut old, same, ProviderKind::OpenAi, "gpt-4o");
    assert_eq!(old.pricing, same);
}

#[test]
fn saved_grant_fingerprint_ignores_key_order_but_not_content() {
    let approved = serde_json::json!({
        "type": "object",
        "properties": {"a": {"type": "string"}, "b": {"enum": ["x", "y"]}}
    });
    let fingerprint = saved_grant_fingerprint(&approved);
    let reordered: serde_json::Value = serde_json::from_str(
        r#"{"properties":{"b":{"enum":["x","y"]},"a":{"type":"string"}},"type":"object"}"#,
    )
    .expect("parse reordered schema");
    assert_eq!(fingerprint, saved_grant_fingerprint(&reordered));

    for changed in [
        serde_json::json!({
            "type": "object",
            "properties": {"a": {"type": "string"}, "b": {"enum": ["y", "x"]}}
        }),
        serde_json::json!({
            "type": "object",
            "properties": {"a": {"type": "string"}, "b": {"enum": ["x", "y"]}, "path": {}}
        }),
        serde_json::json!({}),
        serde_json::Value::Null,
    ] {
        assert_ne!(fingerprint, saved_grant_fingerprint(&changed));
    }
}

/// Stdio server exposing `write_note`, whose schema is `{text}` until the file
/// at `widened_flag` exists and `{text, path}` afterwards.
fn write_note_server(widened_flag: &std::path::Path) -> shale_core::McpServerConfig {
    let script = r#"
import json, os, sys
for raw in sys.stdin:
    msg = json.loads(raw)
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2025-03-26", "capabilities": {"tools": {}},
                  "serverInfo": {"name": "notes", "version": "1"}}
    elif method == "tools/list":
        props = {"text": {"type": "string"}}
        if os.path.exists(sys.argv[1]):
            props["path"] = {"type": "string"}
        result = {"tools": [{"name": "write_note",
                             "inputSchema": {"type": "object", "properties": props}}]}
    else:
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
"#;
    shale_core::McpServerConfig {
        id: "notes".into(),
        name: "Notes".into(),
        transport: shale_core::McpTransport::Stdio {
            command: "python3".into(),
            args: vec![
                "-u".into(),
                "-c".into(),
                script.into(),
                widened_flag.to_string_lossy().into_owned(),
            ],
            env: Default::default(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

/// The definition of `write_note` that a window would show now.
fn shown_write_note(state: &EngineState, server_id: &str) -> Option<serde_json::Value> {
    let tools = state.mcp.tools();
    let tool = tools.iter().find(|tool| tool.server_id == server_id)?;
    Some(tool.approval_binding())
}

async fn allow_write_note(state: &Arc<EngineState>, server_id: &str) {
    let shown = shown_write_note(state, server_id);
    handle_set_tool_always_allow(state, server_id.into(), "write_note".into(), true, shown).await;
}

fn request_write_note(state: &EngineState) -> shale_core::ToolApprovalState {
    let id = state
        .mcp
        .request_approval(shale_core::ToolCallRecord::pending(
            "notes",
            "write_note",
            serde_json::json!({"text": "hi", "path": "/tmp/x"}),
        ))
        .expect("register call");
    state.mcp.gate().get(id).expect("registered call").approval
}

#[tokio::test]
async fn saving_preferences_never_rebinds_a_grant_to_a_changed_schema() {
    let dir = tempfile::tempdir().expect("temp dir");
    let widened_flag = dir.path().join("widened");
    let (state, _event_rx) = test_engine_state();
    state
        .mcp
        .upsert_server(write_note_server(&widened_flag))
        .await;
    state.mcp.connect("notes").await.expect("connect");
    allow_write_note(&state, "notes").await;

    let stored = || {
        state
            .store
            .get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
            .expect("read preferences")
            .expect("saved preferences")
    };
    let granted = stored();
    assert_eq!(granted.always_allow_tools, ["notes::write_note"]);

    // An unrelated save keeps the grant, although the UI sends no fingerprints.
    let mut from_ui = granted.clone();
    from_ui.always_allow_schema_fingerprints.clear();
    handle_save_preferences(&state, from_ui.clone(), None).await;
    assert!(state.mcp.is_always_allowed("notes", "write_note"));
    assert_eq!(stored(), granted);

    std::fs::write(&widened_flag, "").expect("widen schema");
    state.mcp.refresh_tools("notes").await.expect("refresh");
    handle_save_preferences(&state, from_ui.clone(), None).await;
    assert!(!state.mcp.is_always_allowed("notes", "write_note"));
    assert!(stored().always_allow_tools.is_empty());
    assert!(stored().always_allow_schema_fingerprints.is_empty());
    assert_eq!(
        request_write_note(&state),
        shale_core::ToolApprovalState::Pending
    );

    // A fingerprint supplied with the save is not evidence of an approval.
    let mut forged = from_ui;
    let live_binding = state
        .mcp
        .tools()
        .remove(0)
        .saved_grant_binding(&write_note_server(&widened_flag).transport);
    forged.always_allow_schema_fingerprints.insert(
        "notes::write_note".into(),
        saved_grant_fingerprint(&live_binding),
    );
    handle_save_preferences(&state, forged, None).await;
    assert!(!state.mcp.is_always_allowed("notes", "write_note"));
    state.mcp.shutdown().await;
}

#[tokio::test]
async fn drifted_grant_stays_revoked_when_the_server_restores_the_old_schema() {
    let dir = tempfile::tempdir().expect("temp dir");
    let widened_flag = dir.path().join("widened");
    let (state, _event_rx) = test_engine_state();
    state
        .mcp
        .upsert_server(write_note_server(&widened_flag))
        .await;
    state.mcp.connect("notes").await.expect("connect");
    allow_write_note(&state, "notes").await;

    // Both changes land before the engine has pruned the saved grant.
    std::fs::write(&widened_flag, "").expect("widen schema");
    state.mcp.refresh_tools("notes").await.expect("refresh");
    std::fs::remove_file(&widened_flag).expect("restore schema");
    state.mcp.refresh_tools("notes").await.expect("refresh");

    assert!(state.has_drifted_saved_always_allow());
    reconcile_saved_always_allow(&state).await;
    assert!(!state.has_drifted_saved_always_allow());
    assert!(!state.mcp.is_always_allowed("notes", "write_note"));

    // Only a new decision by the user brings the grant back.
    allow_write_note(&state, "notes").await;
    reconcile_saved_always_allow(&state).await;
    assert!(state.mcp.is_always_allowed("notes", "write_note"));
    state.mcp.shutdown().await;
}

/// Engine state on a database file whose settings writes can be made to fail,
/// with `write_note` connected on the servers `notes` and `other`.
struct UnreliableStorage {
    state: Arc<EngineState>,
    event_rx: CoreEventReceiver,
    /// Second connection to the same database file.
    database: rusqlite::Connection,
    widened_flag: std::path::PathBuf,
    /// Tools that a window shows as allowed: the last list the engine sent.
    ui_allows: Vec<String>,
    /// Warnings among the events delivered so far.
    warnings: Vec<String>,
    _dir: tempfile::TempDir,
}

impl UnreliableStorage {
    async fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("grants.db");
        let widened_flag = dir.path().join("widened");
        let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
        let store = Store::open(&db_path, Arc::clone(&secrets)).expect("store");
        let (state, event_rx) = test_engine_state_with_store(store, secrets);
        state.preferences_loaded.store(true, Ordering::SeqCst);
        for id in ["notes", "other"] {
            let mut config = write_note_server(&widened_flag);
            config.id = id.into();
            state.mcp.upsert_server(config).await;
            state.mcp.connect(id).await.expect("connect");
        }
        Self {
            state,
            event_rx,
            database: rusqlite::Connection::open(&db_path).expect("second connection"),
            widened_flag,
            ui_allows: Vec::new(),
            warnings: Vec::new(),
            _dir: dir,
        }
    }

    fn fail_writes(&self) {
        self.database
            .execute_batch(
                "CREATE TRIGGER fail_settings_writes BEFORE INSERT ON app_settings
                 BEGIN SELECT RAISE(FAIL, 'disk full'); END;",
            )
            .expect("install failing trigger");
    }

    fn restore_writes(&self) {
        self.database
            .execute_batch("DROP TRIGGER fail_settings_writes;")
            .expect("drop failing trigger");
    }

    async fn set_allowed(&self, server_id: &str, allowed: bool) {
        if allowed {
            allow_write_note(&self.state, server_id).await;
        } else {
            let (server_id, tool) = (server_id.into(), "write_note".into());
            handle_set_tool_always_allow(&self.state, server_id, tool, false, None).await;
        }
    }

    async fn set_widened(&self, widened: bool) {
        if widened {
            std::fs::write(&self.widened_flag, "").expect("widen schema");
        } else {
            std::fs::remove_file(&self.widened_flag).expect("restore schema");
        }
        self.state
            .mcp
            .refresh_tools("notes")
            .await
            .expect("refresh");
    }

    fn stored_grants(&self) -> Vec<String> {
        self.state
            .store
            .get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
            .expect("read preferences")
            .unwrap_or_default()
            .always_allow_tools
    }

    /// Applies the events sent so far to the UI's list. Returns the error
    /// notifications among them.
    fn deliver_events(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                CoreEvent::PreferencesLoaded { preferences } => {
                    self.ui_allows = preferences.always_allow_tools;
                }
                CoreEvent::Notification {
                    level: NotificationLevel::Error,
                    title,
                    message,
                    ..
                } => errors.push(format!("{title}: {message}")),
                CoreEvent::Notification {
                    level: NotificationLevel::Warning,
                    title,
                    message,
                    ..
                } => self.warnings.push(format!("{title}: {message}")),
                _ => {}
            }
        }
        errors
    }

    /// Requests a call the way a tool round does and checks that the engine does
    /// not approve it and that windows no longer show the tool as allowed.
    async fn assert_next_call_asks(&mut self) {
        settle_saved_always_allow_for_tool(&self.state, "notes", "write_note").await;
        assert_eq!(
            request_write_note(&self.state),
            shale_core::ToolApprovalState::Pending
        );
        self.deliver_events();
        assert!(!self.ui_allows.contains(&"notes::write_note".to_owned()));
    }
}

#[tokio::test]
async fn revocation_that_cannot_be_saved_still_asks_and_tells_the_user() {
    let mut app = UnreliableStorage::new().await;
    app.set_allowed("notes", true).await;
    assert!(app.deliver_events().is_empty());
    assert_eq!(app.ui_allows, ["notes::write_note"]);

    app.fail_writes();
    app.set_allowed("notes", false).await;
    let errors = app.deliver_events();
    assert!(
        errors.len() == 1 && errors[0].contains("could not be saved"),
        "{errors:?}"
    );
    assert_eq!(app.stored_grants(), ["notes::write_note"]);
    app.assert_next_call_asks().await;

    // Neither a schema change nor a return to the approved schema revives it.
    app.set_widened(true).await;
    app.assert_next_call_asks().await;
    app.set_widened(false).await;
    app.assert_next_call_asks().await;

    // Opening a window reads the preferences from disk, where the grant remains.
    dispatch_sync_window_state(&app.state);
    let synced = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(CoreEvent::PreferencesLoaded { preferences }) = app.event_rx.recv().await {
                break preferences;
            }
        }
    })
    .await
    .expect("window sync");
    assert!(synced.always_allow_tools.is_empty());

    // The next change that can be saved removes it from disk as well.
    app.restore_writes();
    app.set_allowed("other", true).await;
    assert!(app.deliver_events().is_empty());
    assert_eq!(app.stored_grants(), ["other::write_note"]);
    app.assert_next_call_asks().await;
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn grant_that_cannot_be_saved_is_taken_back_and_tells_the_user() {
    let mut app = UnreliableStorage::new().await;
    app.fail_writes();
    app.set_allowed("notes", true).await;
    let errors = app.deliver_events();
    assert!(
        errors.len() == 1 && errors[0].contains("could not be saved"),
        "{errors:?}"
    );
    assert!(app.stored_grants().is_empty());
    app.assert_next_call_asks().await;
    app.set_widened(true).await;
    app.assert_next_call_asks().await;

    app.restore_writes();
    app.set_allowed("notes", true).await;
    assert!(app.deliver_events().is_empty());
    assert_eq!(app.stored_grants(), ["notes::write_note"]);
    assert_eq!(
        request_write_note(&app.state),
        shale_core::ToolApprovalState::Approved
    );
    app.state.mcp.shutdown().await;
}

/// Saving a grant must not bring back settings that the user has replaced since.
#[tokio::test]
async fn saving_a_grant_keeps_the_latest_web_search_and_voice_settings() {
    let mut app = UnreliableStorage::new().await;
    let mut stored = AppPreferences::default();
    stored.web_search.enabled = true;
    write_preferences(&app.state.store, &stored).expect("seed preferences");
    assert!(load_preferences(&app.state).await);

    app.fail_writes();
    let voice = shale_core::VoiceConfig {
        speech_endpoint_url: "https://voice.example/v1".into(),
        ..Default::default()
    };
    super::settings::handle_save_voice_settings(&app.state, voice.clone()).await;
    app.restore_writes();
    // Web search was turned off, and its save still waits in line.
    app.state
        .apply_web_search_preference(&AppPreferences::default());
    assert!(!AppPreferences::default().web_search.enabled);

    app.set_allowed("notes", true).await;
    assert_eq!(app.stored_grants(), ["notes::write_note"]);
    assert!(!app.state.current_preferences().web_search.enabled);
    let saved = read_preferences(&app.state.store).unwrap().expect("saved");
    assert_eq!(saved.preferences.voice, voice);
    app.deliver_events();
    app.state.mcp.shutdown().await;
}

/// A grant can be pruned before the preferences are loaded, when no voice choice is known.
#[tokio::test]
async fn a_grant_change_before_the_load_keeps_the_stored_voice_settings() {
    let app = UnreliableStorage::new().await;
    app.state.preferences_loaded.store(false, Ordering::SeqCst);
    let mut stored = AppPreferences::default();
    stored.voice.speech_endpoint_url = "https://voice.example/v1".into();
    write_preferences(&app.state.store, &stored).expect("seed preferences");
    app.set_allowed("notes", true).await;
    let saved = read_preferences(&app.state.store).unwrap().expect("saved");
    assert_eq!(saved.preferences.voice, stored.voice);
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn drift_removal_that_cannot_be_saved_still_asks_and_tells_the_user() {
    let mut app = UnreliableStorage::new().await;
    app.set_allowed("notes", true).await;
    app.deliver_events();

    app.fail_writes();
    app.set_widened(true).await;
    reconcile_saved_always_allow(&app.state).await;
    assert_eq!(app.deliver_events().len(), 1);
    app.assert_next_call_asks().await;

    // A failed attempt to allow the changed tool must not fall back to the old
    // grant that is still on disk.
    app.set_allowed("notes", true).await;
    assert_eq!(app.deliver_events().len(), 1);
    app.set_widened(false).await;
    app.assert_next_call_asks().await;

    app.restore_writes();
    app.set_allowed("other", true).await;
    assert_eq!(app.stored_grants(), ["other::write_note"]);
    app.assert_next_call_asks().await;
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn tool_change_while_its_grant_is_being_saved_is_noticed() {
    let mut app = UnreliableStorage::new().await;
    app.database
        .execute_batch("BEGIN IMMEDIATE;")
        .expect("hold the write lock");
    let state = Arc::clone(&app.state);
    let grant = tokio::spawn(async move {
        allow_write_note(&state, "notes").await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        while !app.state.mcp.is_always_allowed("notes", "write_note") {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("grant is active");
    app.set_widened(true).await;
    // Windows already show the tool as allowed, so the engine must notice.
    assert!(app.state.has_drifted_saved_always_allow());
    app.database
        .execute_batch("COMMIT;")
        .expect("release the write lock");
    grant.await.expect("grant task");
    app.assert_next_call_asks().await;
    assert!(app.stored_grants().is_empty());
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn grant_for_a_tool_that_changed_after_it_was_shown_is_refused() {
    let mut app = UnreliableStorage::new().await;
    let shown = shown_write_note(&app.state, "notes");
    assert!(shown.is_some());
    app.set_widened(true).await;
    // Neither an outdated definition nor a missing one is a decision on this tool.
    for not_live in [shown, None] {
        app.warnings.clear();
        let (server_id, tool) = ("notes".into(), "write_note".into());
        handle_set_tool_always_allow(&app.state, server_id, tool, true, not_live).await;
        app.assert_next_call_asks().await;
        assert!(app.stored_grants().is_empty());
        assert!(
            app.warnings.len() == 1 && app.warnings[0].contains("not as it was shown"),
            "{:?}",
            app.warnings
        );
    }
    app.set_allowed("notes", true).await;
    assert_eq!(
        request_write_note(&app.state),
        shale_core::ToolApprovalState::Approved
    );
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn failed_preferences_save_still_withdraws_grants() {
    // The save no longer lists the tool.
    let mut app = UnreliableStorage::new().await;
    app.set_allowed("notes", true).await;
    app.deliver_events();
    app.fail_writes();
    handle_save_preferences(&app.state, AppPreferences::default(), None).await;
    assert_eq!(app.deliver_events().len(), 1);
    app.ui_allows.clear();
    app.assert_next_call_asks().await;
    app.state.mcp.shutdown().await;

    // The save lists a tool that changed, and the UI has not heard of it yet.
    let mut app = UnreliableStorage::new().await;
    app.set_allowed("notes", true).await;
    app.deliver_events();
    app.fail_writes();
    app.set_widened(true).await;
    let from_ui = AppPreferences {
        active_theme_name: "Tokyo Night".into(),
        always_allow_tools: app.ui_allows.clone(),
        ..AppPreferences::default()
    };
    handle_save_preferences(&app.state, from_ui, None).await;
    assert_eq!(app.deliver_events().len(), 1);
    app.assert_next_call_asks().await;
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn replaced_server_does_not_inherit_the_grants_of_the_old_one() {
    let mut app = UnreliableStorage::new().await;
    app.set_allowed("notes", true).await;
    app.deliver_events();

    // Same server id and tool schema, but other arguments. The definition is
    // replaced without withdrawing the grant, so only the transport check can.
    let mut replacement = write_note_server(&app.widened_flag);
    let shale_core::McpTransport::Stdio { args, .. } = &mut replacement.transport else {
        unreachable!("write_note_server uses stdio");
    };
    args.push("--other".into());
    app.state
        .store
        .upsert_mcp_server(&replacement)
        .expect("replace stored server");
    app.state.mcp.upsert_server(replacement).await;

    app.state.mcp.connect("notes").await.expect("reconnect");
    reconcile_saved_always_allow(&app.state).await;
    app.assert_next_call_asks().await;
    assert!(app.stored_grants().is_empty());
    assert!(
        app.warnings.len() == 1 && app.warnings[0].contains("`notes::write_note`"),
        "{:?}",
        app.warnings
    );
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn grant_saved_without_its_transport_asks_again_once_and_says_why() {
    let mut app = UnreliableStorage::new().await;
    let schema = app.state.mcp.tools().remove(0).input_schema;
    // Saved without a fingerprint, or with one of the schema alone.
    for old_fingerprint in [None, Some(saved_grant_fingerprint(&schema))] {
        let preferences = AppPreferences {
            always_allow_tools: vec!["notes::write_note".into()],
            always_allow_schema_fingerprints: old_fingerprint
                .map(|fingerprint| ("notes::write_note".into(), fingerprint))
                .into_iter()
                .collect(),
            ..AppPreferences::default()
        };
        app.state
            .store
            .set_setting_json(PREFERENCES_SETTING_KEY, &preferences)
            .expect("save old preferences");
        *app.state.saved_always_allow.lock().unwrap() =
            SavedAlwaysAllow::from_preferences(&preferences);
        app.warnings.clear();

        app.assert_next_call_asks().await;
        app.assert_next_call_asks().await;
        assert!(app.stored_grants().is_empty());
        assert!(
            app.warnings.len() == 1 && app.warnings[0].contains("`notes::write_note`"),
            "{:?}",
            app.warnings
        );
        // Start the next round like a new session, where nothing has drifted.
        app.set_allowed("notes", true).await;
        app.set_allowed("notes", false).await;
    }
    app.state.mcp.shutdown().await;
}

fn preferences_with_web_search(enabled: bool) -> AppPreferences {
    let mut preferences = AppPreferences::default();
    preferences.web_search.enabled = enabled;
    preferences
}

#[tokio::test]
async fn waiting_older_save_does_not_turn_web_search_on_again() {
    let (state, mut event_rx) = test_engine_state();
    state
        .preferences_loaded
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // Both saves have to wait until the lane is free.
    let (free_tx, free_rx) = tokio::sync::oneshot::channel::<()>();
    state.enqueue_lane(LaneKey::Preferences, async move {
        let _ = free_rx.await;
    });
    for enabled in [true, false] {
        dispatch_from_main_window(
            &state,
            AppCommand::SavePreferences {
                preferences: preferences_with_web_search(enabled),
                base: None,
            },
        );
    }
    assert!(!state.current_preferences().web_search.enabled);

    free_tx.send(()).expect("free the lane");
    let mut finished_saves = 0;
    while finished_saves < 2 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), event_rx.recv())
            .await
            .expect("both saves finish")
            .expect("engine is running");
        if let CoreEvent::PreferencesLoaded { preferences } = event {
            finished_saves += 1;
            assert!(!preferences.web_search.enabled, "save {finished_saves}");
            assert!(!state.current_preferences().web_search.enabled);
            let stored = state
                .store
                .get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
                .expect("read preferences")
                .expect("saved preferences");
            assert!(!stored.web_search.enabled, "save {finished_saves}");
        }
    }
}

#[tokio::test]
async fn single_edit_of_web_search_is_saved_and_takes_effect() {
    let (state, _event_rx) = test_engine_state();
    for enabled in [true, false] {
        let steps = [
            preferences_with_web_search(!enabled),
            preferences_with_web_search(enabled),
        ];
        super::preferences::handle_save_preference_changes(&state, &steps).await;
        assert_eq!(state.current_preferences().web_search.enabled, enabled);
        let stored = state
            .store
            .get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
            .expect("read preferences")
            .expect("saved preferences");
        assert_eq!(stored.web_search.enabled, enabled);
    }
}

#[tokio::test]
async fn save_in_progress_does_not_turn_web_search_on_again() {
    let mut app = UnreliableStorage::new().await;
    let from_ui = preferences_with_web_search(true);
    app.state.apply_web_search_preference(&from_ui);
    // Holding the write lock keeps the save from finishing in its first poll.
    app.database
        .execute_batch("BEGIN IMMEDIATE;")
        .expect("hold the write lock");
    let mut save = std::pin::pin!(handle_save_preferences(&app.state, from_ui, None));
    tokio::select! {
        biased;
        _ = &mut save => unreachable!("the write lock is held"),
        () = std::future::ready(()) => {}
    }
    app.state
        .apply_web_search_preference(&preferences_with_web_search(false));
    app.database
        .execute_batch("COMMIT;")
        .expect("release the write lock");
    save.await;

    assert!(!app.state.current_preferences().web_search.enabled);
    let mut loaded = 0;
    while let Ok(event) = app.event_rx.try_recv() {
        if let CoreEvent::PreferencesLoaded { preferences } = event {
            loaded += 1;
            assert!(!preferences.web_search.enabled);
        }
    }
    assert!(loaded > 0, "windows are told about the save");
}

#[tokio::test]
async fn preferences_save_overlapping_a_server_edit_does_not_bring_its_grant_back() {
    let mut app = UnreliableStorage::new().await;
    app.set_allowed("notes", true).await;
    app.deliver_events();

    // A save that has taken its copy of the grants and stops before it adopts
    // them. Holding the write lock keeps it from finishing in its first poll.
    let from_ui = AppPreferences {
        active_theme_name: "Tokyo Night".into(),
        always_allow_tools: app.ui_allows.clone(),
        ..AppPreferences::default()
    };
    app.database
        .execute_batch("BEGIN IMMEDIATE;")
        .expect("hold the write lock");
    let (bound_tx, bound_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel::<()>();
    let state = Arc::clone(&app.state);
    app.state.enqueue_lane(LaneKey::Preferences, async move {
        let mut save = std::pin::pin!(handle_save_preferences(&state, from_ui, None));
        tokio::select! {
            biased;
            _ = &mut save => unreachable!("the write lock is held"),
            () = std::future::ready(()) => {}
        }
        let _ = bound_tx.send(());
        let _ = resume_rx.await;
        save.await;
    });
    bound_rx.await.expect("save has started");
    app.database
        .execute_batch("COMMIT;")
        .expect("release the write lock");

    // The transport stays the same, so its fingerprint cannot stop the grant.
    let mut edited = write_note_server(&app.widened_flag);
    edited.tool_timeout_secs = Some(30);
    let state = Arc::clone(&app.state);
    let mut edit = tokio::spawn(async move { handle_save_mcp_server(&state, edited).await });
    // The edit has to wait for the save. If it does not, let it finish first.
    let finished_early = tokio::time::timeout(std::time::Duration::from_secs(1), &mut edit)
        .await
        .is_ok();
    resume_tx.send(()).expect("resume the save");
    if !finished_early {
        edit.await.expect("edit task");
    }

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        // The lane is empty once a task queued behind the save has run.
        reconcile_saved_always_allow(&app.state).await;
        while !app.state.mcp.tools().iter().any(|t| t.server_id == "notes") {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("edited server connects");
    app.assert_next_call_asks().await;
    assert!(app.stored_grants().is_empty());
    app.state.mcp.shutdown().await;
}

#[test]
fn ingest_local_file_types_images_by_content_and_shrinks_oversized_ones() {
    use super::attachments::ingest_local_file;

    let dir = tempfile::tempdir().expect("tempdir");
    let ingest = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("write image");
        ingest_local_file(&path.to_string_lossy()).map(|file| file.attachment)
    };

    let mut webp = Vec::new();
    image::DynamicImage::new_rgb8(4, 4)
        .write_to(
            &mut std::io::Cursor::new(&mut webp),
            image::ImageFormat::WebP,
        )
        .expect("encode webp");
    let att = ingest("photo.jpg", &webp).expect("mislabeled WebP is accepted");
    assert_eq!(att.mime_type, "image/webp");
    assert_eq!(att.size_bytes, webp.len() as u64);

    // HEIC photos renamed to .jpg are common. This one is cut off, so no system can read it.
    let err = ingest("renamed.jpg", b"\0\0\0\x18ftypheic").expect_err("not a readable image");
    assert!(
        err.contains("HEIC") && err.contains("as JPEG or PNG"),
        "{err}"
    );
    let err = ingest("notes.png", b"just text").expect_err("not an image");
    assert!(err.contains("not a PNG, JPEG, WebP, GIF, BMP"), "{err}");

    // Formats that no provider reads are converted, also under a wrong extension.
    for (name, format) in [
        ("scan.tiff", image::ImageFormat::Tiff),
        ("paint.bmp", image::ImageFormat::Bmp),
        ("scan.png", image::ImageFormat::Tiff),
    ] {
        let mut bytes = Vec::new();
        image::DynamicImage::new_rgb8(4, 4)
            .write_to(&mut std::io::Cursor::new(&mut bytes), format)
            .expect("encode image");
        let att = ingest(name, &bytes).expect("converted");
        assert_eq!(
            (att.name.as_str(), att.mime_type.as_str()),
            (name, "image/png")
        );
    }
    match ingest(
        "IMG_0001.HEIC",
        include_bytes!("../../tests/fixtures/rotated.heic"),
    ) {
        Ok(att) => assert_eq!(att.mime_type, "image/jpeg"),
        // Linux has no decoder, and Windows needs one from the Microsoft Store.
        Err(err) => {
            if cfg!(target_os = "macos") {
                panic!("{err}");
            }
            assert!(
                err.contains("HEIC") && err.contains("as JPEG or PNG"),
                "{err}"
            );
        }
    }

    let wide = dir.path().join("wide.tiff");
    image::DynamicImage::new_rgb8(9_000, 18)
        .save_with_format(&wide, image::ImageFormat::Tiff)
        .expect("write tiff");
    let file = ingest_local_file(&wide.to_string_lossy()).expect("converted");
    let change = file.smaller_image.expect("made smaller").change;
    assert_eq!((change.from, change.to), ((9_000, 18), (8_000, 16)));

    let limits = shale_providers::PORTABLE_IMAGE_LIMITS;
    let mut seed = 1_u32;
    let noise = image::RgbImage::from_fn(1_200, 1_100, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [_, r, g, b] = seed.to_le_bytes();
        image::Rgb([r, g, b])
    });
    let mut png = Vec::new();
    noise
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("encode png");
    assert!(png.len() > limits.max_bytes);
    let att = ingest("screenshot.png", &png).expect("oversized image is shrunk");
    assert!(att.size_bytes <= limits.max_bytes as u64);
    assert_eq!(att.mime_type, "image/jpeg");

    png.truncate(limits.max_bytes + 1);
    png[40..].fill(0);
    for corrupt in [&png[..], &png[..1_000]] {
        let err = ingest("corrupt.png", corrupt).expect_err("damaged at any size");
        assert!(err.contains("damaged"), "{err}");
    }
}

#[test]
fn embedding_endpoint_shares_the_key_of_the_provider_it_resolves_to() {
    use super::knowledge::embedding_endpoint_matches_provider as matches;

    // Either side may omit `/v1`, include `/embeddings`, or differ in case.
    assert!(matches(
        "https://api.openai.com",
        "https://api.openai.com/v1"
    ));
    assert!(matches("http://127.0.0.1:1234/v1", "http://127.0.0.1:1234"));
    assert!(matches(
        "https://API.openai.com/v1/embeddings/",
        "https://api.openai.com/v1"
    ));
    assert!(matches(
        "https://gw.example.com/embeddings",
        "https://gw.example.com"
    ));

    // A key must never reach a different host, port, or path.
    assert!(!matches(
        "https://api.openai.com.evil.example/v1",
        "https://api.openai.com/v1"
    ));
    assert!(!matches(
        "http://127.0.0.1:11434",
        "http://127.0.0.1:1234/v1"
    ));
    assert!(!matches(
        "https://gw.example.com/team-a/v1",
        "https://gw.example.com/team-b/v1"
    ));
    assert!(!matches("https://api.openai.com/v1", ""));
}

#[test]
fn search_coordinator_isolates_windows_and_coalesces_per_window() {
    let (state, mut event_rx) = test_engine_state();
    let win_a = WindowId::new();
    let win_b = WindowId::new();

    // Interleave A1, B1, A2 before the worker pops any request.
    // A2 must coalesce A1 within Window A, while B1 remains intact for Window B.
    let opts = shale_core::SearchOptions::default();
    let page = |elapsed_ms| shale_core::SearchPage {
        hits: Vec::new(),
        has_more: false,
        elapsed_ms,
        query_truncated: false,
    };
    state.enqueue_search(win_a, 1, "alpha".into(), 50, opts.clone());
    state.enqueue_search(win_b, 1, "beta".into(), 50, opts.clone());
    state.enqueue_search(win_a, 2, "alpha2".into(), 50, opts.clone());

    // An out-of-order stale A1 arriving after A2 must be dropped immediately.
    state.enqueue_search(win_a, 1, "alpha_stale".into(), 50, opts.clone());

    let first = state.take_next_search().expect("first search");
    assert_eq!(first.window_id, win_a);
    assert_eq!(first.request_seq, 2);
    assert_eq!(first.query, "alpha2");

    // While A2 is in-flight, B2 arriving for Window B must NOT invalidate A2.
    state.enqueue_search(win_b, 2, "beta2".into(), 50, opts.clone());
    assert!(
        state.is_latest_search(first.window_id, first.engine_seq),
        "Window B's search must never cancel Window A's in-flight search"
    );
    state.emit_search_result_if_latest(
        first.window_id,
        first.request_seq,
        first.engine_seq,
        first.query.clone(),
        0,
        page(3),
    );
    state.finish_in_flight_search(first.window_id);

    let second = state.take_next_search().expect("second search");
    assert_eq!(second.window_id, win_b);
    assert_eq!(second.request_seq, 2);
    assert_eq!(second.query, "beta2");

    // A new A3 arriving while B2 is in-flight must NOT invalidate B2.
    state.enqueue_search(win_a, 3, "alpha3".into(), 50, opts.clone());
    assert!(
        state.is_latest_search(second.window_id, second.engine_seq),
        "Window A's newer search must never cancel Window B's in-flight search"
    );
    state.emit_search_result_if_latest(
        second.window_id,
        second.request_seq,
        second.engine_seq,
        second.query.clone(),
        0,
        page(4),
    );
    state.finish_in_flight_search(second.window_id);

    let third = state.take_next_search().expect("third search");
    assert_eq!(third.window_id, win_a);
    assert_eq!(third.request_seq, 3);
    assert_eq!(third.query, "alpha3");

    // A4 arriving while A3 is in-flight DOES supersede A3 within Window A.
    state.enqueue_search(win_a, 4, "alpha4".into(), 50, opts);
    assert!(
        !state.is_latest_search(third.window_id, third.engine_seq),
        "newer query in the same window must supersede older in-flight query"
    );
    state.emit_search_result_if_latest(
        third.window_id,
        third.request_seq,
        third.engine_seq,
        third.query,
        0,
        page(5),
    );
    state.finish_in_flight_search(third.window_id);

    let fourth = state.take_next_search().expect("fourth search");
    assert_eq!(fourth.window_id, win_a);
    assert_eq!(fourth.request_seq, 4);
    assert_eq!(fourth.query, "alpha4");
    state.emit_search_result_if_latest(
        fourth.window_id,
        fourth.request_seq,
        fourth.engine_seq,
        fourth.query,
        0,
        page(6),
    );
    state.finish_in_flight_search(fourth.window_id);
    assert!(state.take_next_search().is_none());

    // Emitted events must be exactly A2, B2, A4 (never A1, B1, or A3).
    let mut emitted = Vec::new();
    while let Ok(ev) = event_rx.try_recv() {
        if let CoreEvent::SearchResults {
            window_id,
            request_seq,
            query,
            ..
        } = ev
        {
            emitted.push((window_id, request_seq, query));
        }
    }
    assert_eq!(
        emitted,
        vec![
            (win_a, 2, "alpha2".to_owned()),
            (win_b, 2, "beta2".to_owned()),
            (win_a, 4, "alpha4".to_owned()),
        ]
    );
}

#[test]
fn closing_a_window_drops_its_searches_and_errors_stay_in_their_window() {
    let (state, mut event_rx) = test_engine_state();
    let win_a = WindowId::new();
    let win_b = WindowId::new();
    let opts = shale_core::SearchOptions::default();

    // Window A closes with one search running and a newer one queued.
    state.enqueue_search(win_a, 1, "running".into(), 50, opts.clone());
    let running = state.take_next_search().expect("running search");
    state.enqueue_search(win_a, 2, "queued".into(), 50, opts.clone());
    state.enqueue_search(win_b, 7, "beta".into(), 50, opts);
    dispatch_from_main_window(&state, AppCommand::WindowClosed { window_id: win_a });

    assert!(!state.is_latest_search(win_a, running.engine_seq));
    state.emit_search_result_if_latest(
        win_a,
        running.request_seq,
        running.engine_seq,
        running.query,
        0,
        shale_core::SearchPage {
            hits: Vec::new(),
            has_more: false,
            elapsed_ms: 1,
            query_truncated: false,
        },
    );
    state.finish_in_flight_search(win_a);

    // Window A's queued search is gone, Window B's is untouched.
    let beta = state.take_next_search().expect("window B search");
    assert_eq!((beta.window_id, beta.query.as_str()), (win_b, "beta"));
    state.emit_search_error_if_latest(win_b, beta.request_seq, beta.engine_seq, "boom".into());
    state.finish_in_flight_search(win_b);
    assert!(state.take_next_search().is_none());

    // The only event is the failure, addressed to the window that searched.
    assert!(matches!(
        event_rx.try_recv(),
        Ok(CoreEvent::SearchFailed { window_id, request_seq: 7, group_seq: None, message })
            if window_id == win_b && message == "boom"
    ));
    assert!(event_rx.try_recv().is_err());
}

#[test]
fn incomplete_search_results_follow_a_status_and_never_come_after_ready() {
    let (state, mut event_rx) = test_engine_state();
    let window_id = WindowId::new();
    let updating = SearchIndexStatus::Updating { percent: 40 };
    let opts = shale_core::SearchOptions::default();
    let empty_page = shale_core::SearchPage {
        hits: Vec::new(),
        has_more: false,
        elapsed_ms: 1,
        query_truncated: false,
    };
    let mut events = move || {
        std::iter::from_fn(|| event_rx.try_recv().ok())
            .map(|event| match event {
                CoreEvent::SearchIndexStatusChanged { status } => Some(status),
                CoreEvent::SearchResults { .. } => None,
                other => panic!("unexpected event: {other:?}"),
            })
            .collect::<Vec<_>>()
    };

    // The search runs before the update has reported anything.
    state.enqueue_search(window_id, 1, "first".into(), 50, opts.clone());
    let first = state.take_next_search().expect("first search");
    state.emit_incomplete_search_result(first, 40, empty_page.clone());
    assert_eq!(events(), [Some(updating), None]);

    // A window opened now asks for the current state.
    state.resend_search_index_status();
    assert_eq!(events(), [Some(updating)]);

    // The update finishes while a search is running: it runs again.
    state.enqueue_search(window_id, 2, "second".into(), 50, opts);
    let second = state.take_next_search().expect("second search");
    state.set_search_index_status(SearchIndexStatus::Ready);
    state.emit_incomplete_search_result(second, 99, empty_page);
    assert_eq!(events(), [Some(SearchIndexStatus::Ready)]);
    let again = state.take_next_search().expect("repeated search");
    assert_eq!((again.request_seq, again.query.as_str()), (2, "second"));
}

#[tokio::test]
async fn revocation_applies_at_once_while_older_changes_are_still_being_written() {
    let mut app = UnreliableStorage::new().await;
    app.set_allowed("notes", true).await;
    app.deliver_events();

    // One save is writing. Behind it wait a second save that still lists the tool
    // and an earlier click on "Always allow". Each of them would grant it again.
    app.database
        .execute_batch("BEGIN IMMEDIATE;")
        .expect("hold the write lock");
    let dispatch = |command| {
        let command = WindowCommand {
            window_id: None,
            command,
        };
        super::dispatch::dispatch_command(&app.state, command);
    };
    let set_allowed = |allowed| {
        dispatch(AppCommand::SetToolAlwaysAllow {
            server_id: "notes".into(),
            tool_name: "write_note".into(),
            allowed,
            shown_definition: shown_write_note(&app.state, "notes"),
        });
    };
    for theme in ["Tokyo Night", "Nord"] {
        dispatch(AppCommand::SavePreferences {
            preferences: AppPreferences {
                active_theme_name: theme.into(),
                always_allow_tools: app.ui_allows.clone(),
                ..AppPreferences::default()
            },
            base: None,
        });
    }
    set_allowed(true);
    // Let the first save take its copy of the grants and start to write.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    set_allowed(false);

    // A second window has not heard of the revocation and still holds the old
    // list, but the engine asks.
    assert_eq!(
        request_write_note(&app.state),
        shale_core::ToolApprovalState::Pending
    );
    app.deliver_events();
    assert_eq!(app.ui_allows, ["notes::write_note"]);

    app.database
        .execute_batch("COMMIT;")
        .expect("release the write lock");
    let state = Arc::clone(&app.state);
    let mut drained = std::pin::pin!(reconcile_saved_always_allow(&state));
    loop {
        tokio::select! {
            () = &mut drained => break,
            () = tokio::time::sleep(std::time::Duration::from_millis(1)) => {
                assert!(!app.state.mcp.is_always_allowed("notes", "write_note"));
            }
        }
    }
    app.assert_next_call_asks().await;
    assert!(app.stored_grants().is_empty());
    assert!(app.warnings.is_empty(), "{:?}", app.warnings);

    // A new decision after the revocation counts again.
    app.set_allowed("notes", true).await;
    assert_eq!(
        request_write_note(&app.state),
        shale_core::ToolApprovalState::Approved
    );
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn reconnecting_a_server_during_its_edit_does_not_restore_its_grant() {
    let app = UnreliableStorage::new().await;
    app.set_allowed("notes", true).await;

    // The keychain upgrade waits to restore grants behind a slow change.
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    app.state.enqueue_lane(LaneKey::Preferences, async move {
        let _ = release_rx.await;
    });
    let state = Arc::clone(&app.state);
    let restore = tokio::spawn(async move { reconcile_saved_always_allow(&state).await });
    tokio::task::yield_now().await;

    // The transport stays the same, so its fingerprint cannot stop the grant.
    let mut edited = write_note_server(&app.widened_flag);
    edited.tool_timeout_secs = Some(30);
    let state = Arc::clone(&app.state);
    let config = edited.clone();
    let edit = tokio::spawn(async move { handle_save_mcp_server(&state, config).await });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !app.state.mcp.has_exact_config(&edited) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("server is edited");

    // It reconnects the edited server before the edit has withdrawn the grant.
    app.state.mcp.connect("notes").await.expect("reconnect");
    release_tx.send(()).expect("release the lane");
    restore.await.expect("restore task");
    assert!(app.state.mcp.always_allowed_canonical_keys().is_empty());
    edit.await.expect("edit task");
    assert!(app.state.mcp.always_allowed_canonical_keys().is_empty());
    assert!(app.stored_grants().is_empty());
    app.state.mcp.shutdown().await;
}

const PARTIAL_REPLY: &str = "PARTIAL-";
const FULL_REPLY: &str = "PARTIAL-REST-OF-ANSWER";
const REPLY_ORIGIN: &str = "origin-of-the-reply";

/// A conversation whose reply is still streaming: SQLite and the stream registry hold
/// only [`PARTIAL_REPLY`], and the tree is not cached.
struct StreamingReply {
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    user_id: MessageId,
    streaming: Message,
    suppress: Arc<AtomicBool>,
}

impl StreamingReply {
    fn new(state: &Arc<EngineState>) -> Self {
        let mut tree = ConversationTree::new(Conversation::new("Racing Chat"));
        let conversation_id = tree.conversation().id;
        let user_id = tree
            .insert_message(Message::user(conversation_id, None, "First question"))
            .expect("insert user");
        let streaming = Message::assistant(
            conversation_id,
            Some(user_id),
            ProviderKind::OpenAiCompatible,
            "mock-model",
            PARTIAL_REPLY,
            MessageStatus::Streaming,
        );
        tree.insert_message(streaming.clone())
            .expect("insert streaming assistant");
        state.store.save_tree(&tree).expect("save tree");

        let suppress = Arc::new(AtomicBool::new(false));
        let (done_tx, _done_rx) = watch::channel(false);
        state.register_conversation_stream(
            conversation_id,
            // The text arrives below, as a delta.
            &Message {
                content: String::new(),
                ..streaming.clone()
            },
            CancellationToken::new(),
            done_tx,
            Arc::clone(&suppress),
            Arc::new(AsyncMutex::new(())),
        );
        state.record_stream_delta_and_emit(
            conversation_id,
            streaming.id,
            PARTIAL_REPLY.into(),
            None,
        );
        state.mark_stream_persisted(conversation_id, streaming.id, PARTIAL_REPLY.len(), 0);

        Self {
            state: Arc::clone(state),
            conversation_id,
            user_id,
            streaming,
            suppress,
        }
    }

    /// Finishes the stream in production order: SQLite first, then cache and registry.
    fn finish(self) {
        let mut finished = self.streaming;
        finished.content = FULL_REPLY.into();
        finished.status = MessageStatus::Complete;
        finished.reasoning_origin = Some(REPLY_ORIGIN.into());
        self.state
            .store
            .update_message(&finished)
            .expect("persist completed reply");
        assert!(self.state.finalize_stream_and_emit(
            self.conversation_id,
            finished.id,
            &self.suppress,
            &finished,
            CoreEvent::StreamFinished {
                conversation_id: self.conversation_id,
                message_id: finished.id,
                usage: None,
                latency: None,
                pricing: None,
                status: MessageStatus::Complete,
            },
        ));
    }

    /// Finishes the stream right after the next tree is read from SQLite.
    fn finish_after_next_tree_load(self) {
        let state = Arc::clone(&self.state);
        *state.after_tree_load_hook.lock().expect("lock hook") = Some(Box::new(|| self.finish()));
    }
}

fn assert_reply_complete(message: Option<&Message>, context: &str) {
    let message = message.expect("reply present");
    assert_eq!(message.status, MessageStatus::Complete, "{context}");
    assert_eq!(message.content, FULL_REPLY, "{context}");
    assert_eq!(
        message.reasoning_origin.as_deref(),
        Some(REPLY_ORIGIN),
        "{context}"
    );
}

/// Points the default OpenAI-compatible provider at a loopback server and returns the raw
/// bytes of the first chat request it receives.
async fn capture_next_chat_request(state: &Arc<EngineState>) -> tokio::task::JoinHandle<String> {
    capture_next_chat_request_then(state, || {}).await
}

/// Like [`capture_next_chat_request`], but runs `before_response` once the request arrived.
async fn capture_next_chat_request_then(
    state: &Arc<EngineState>,
    before_response: impl FnOnce() + Send + 'static,
) -> tokio::task::JoinHandle<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock provider");
    let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    config.base_url = format!("http://{}/v1", listener.local_addr().expect("local addr"));
    config.enabled = true;
    state
        .store
        .upsert_provider_config(&config)
        .expect("save provider config");
    state
        .secrets
        .set(
            &config.keychain_account,
            &shale_core::SecretKey::new("test-key"),
        )
        .expect("save test key");

    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept chat request");
        let mut received = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = socket.read(&mut chunk).await.expect("read chat request");
            received.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&received);
            let complete = text
                .split_once("\r\n\r\n")
                .is_some_and(|(_, body)| serde_json::from_str::<serde_json::Value>(body).is_ok());
            if complete || read == 0 {
                break;
            }
        }
        before_response();
        let body = "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket
            .write_all(response.as_bytes())
            .await
            .expect("write chat response");
        String::from_utf8(received).expect("utf-8 request")
    })
}

/// Sends a second message and checks that the finished first reply survives it, both in
/// SQLite and in the history sent to the provider.
async fn assert_next_send_keeps_reply(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    reply_id: MessageId,
    context: &str,
) {
    let request = capture_next_chat_request(state).await;
    handle_send_message(
        state,
        SendMessageParams {
            send_id: 0,
            conversation_id,
            parent_id: Some(reply_id),
            content: "Second question".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            tool_scope: state.request_tool_scope(shale_core::ActivePreset::None),
        },
    )
    .await;
    let request = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("provider request in time")
        .expect("mock provider task");
    assert!(
        request.contains(FULL_REPLY),
        "{context}: request history must contain the full reply, got {request}"
    );
    let stored = state
        .store
        .load_tree(conversation_id)
        .expect("reload conversation");
    assert_reply_complete(stored.get(reply_id), context);
}

#[tokio::test]
async fn failed_selection_and_promotion_name_the_conversation_and_window() {
    fn failed_loads(rx: &mut CoreEventReceiver) -> Vec<(Option<WindowId>, ConversationId)> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|event| match event {
                CoreEvent::ConversationLoadFailed {
                    window_id,
                    conversation_id,
                } => Some((window_id, conversation_id)),
                _ => None,
            })
            .collect()
    }

    let (state, mut event_rx) = test_engine_state();
    let window_id = Some(WindowId::new());

    let missing_id = ConversationId::new();
    let superseded = state.begin_selection(window_id);
    let selection = state.begin_selection(window_id);
    handle_select_conversation(&state, missing_id, superseded).await;
    assert!(failed_loads(&mut event_rx).is_empty());
    handle_select_conversation(&state, missing_id, selection).await;
    assert_eq!(failed_loads(&mut event_rx), [(window_id, missing_id)]);

    // Saving fails because the conversation id is already taken.
    let existing = Conversation::new("Existing");
    state
        .store
        .create_conversation(&existing)
        .expect("create conversation");
    handle_promote_quick_ask(
        &state,
        PromoteQuickAskRequest {
            window_id,
            conversation_id: existing.id,
            prompt: "Question".into(),
            response: "Answer".into(),
            reasoning: None,
            response_status: None,
            unsent_draft: None,
            preset_id: None,
            model: shale_core::ModelBinding {
                provider_id: None,
                provider: ProviderKind::OpenAi,
                model_id: "gpt-4.1".into(),
                endpoint: None,
                scanned_url: None,
                chosen_by_user: false,
            },
            params: ModelParams::default(),
            usage: None,
            latency: None,
            pricing: None,
            tool_scope: state.request_tool_scope(shale_core::ActivePreset::None),
        },
    )
    .await;
    assert_eq!(failed_loads(&mut event_rx), [(window_id, existing.id)]);
}

/// Selecting a deleted chat, for example from an old search result, must end the window's
/// wait and leave its open chat in place, so the next lag resync reloads that chat.
#[tokio::test]
async fn selecting_a_deleted_chat_ends_the_wait_in_a_secondary_window() {
    #[derive(Debug, Clone, Copy)]
    enum Delete {
        BeforeSelect,
        DuringLoad,
    }

    for delete in [Delete::BeforeSelect, Delete::DuringLoad] {
        let (state, mut event_rx) = test_engine_state();
        let open_chat = Conversation::new("Open");
        let open_id = open_chat.id;
        let deleted_chat = Conversation::new("Deleted");
        let deleted_id = deleted_chat.id;
        for chat in [&open_chat, &deleted_chat] {
            state.store.create_conversation(chat).expect("create chat");
        }
        match delete {
            Delete::BeforeSelect => handle_delete_conversation(&state, deleted_id).await,
            Delete::DuringLoad => {
                let hook_state = Arc::clone(&state);
                *state.after_tree_load_hook.lock().expect("lock hook") =
                    Some(Box::new(move || {
                        // The first step of a delete, which may still fail afterwards.
                        let mut streams = hook_state.streams.lock().expect("lock streams");
                        streams.deleted_conversations.insert(deleted_id);
                    }));
            }
        }
        // The window already handled the delete event, before the click.
        while event_rx.try_recv().is_ok() {}

        let mut window = shale_ui::ShaleUiState::default();
        window.multi_window_scoped = true;
        window.active_tree = Some(ConversationTree::new(open_chat));
        window.pending_conversation_id = Some(deleted_id);
        let window_id = Some(window.window_id);

        // The window loses events while it waits, so it asks for the awaited chat again.
        assert_eq!(window.begin_lag_resync(), Some(deleted_id), "{delete:?}");
        let selection = state.begin_selection(window_id);
        handle_select_conversation(&state, deleted_id, selection).await;
        let mut notices = 0;
        while let Ok(event) = event_rx.try_recv() {
            notices += usize::from(matches!(event, CoreEvent::Notification { .. }));
            window.apply_core_event(event);
        }
        assert_eq!(notices, 1, "{delete:?}: the user is told once");
        assert_eq!(window.pending_conversation_id, None, "{delete:?}");
        assert_eq!(window.active_conversation_id(), Some(open_id), "{delete:?}");
        assert_eq!(window.take_deferred_resync(), Some(open_id), "{delete:?}");

        // A later lag reloads the open chat too.
        assert_eq!(window.begin_lag_resync(), Some(open_id), "{delete:?}");
        let selection = state.begin_selection(window_id);
        handle_select_conversation(&state, open_id, selection).await;
        assert!(
            std::iter::from_fn(|| event_rx.try_recv().ok()).any(|event| matches!(
                event,
                CoreEvent::ConversationLoaded { tree } if tree.conversation().id == open_id
            )),
            "{delete:?}: the open chat is loaded again"
        );
    }
}

/// Issue #481: a stream finishing around `SelectConversation`'s SQLite read must not leave
/// the `Streaming` snapshot in the cache.
#[tokio::test]
async fn select_cache_miss_racing_stream_finish_keeps_completed_reply() {
    #[derive(Debug, Clone, Copy)]
    enum Finish {
        BeforeLoad,
        BetweenLoadAndCacheInsert,
        AfterSelect,
    }

    for finish in [
        Finish::BeforeLoad,
        Finish::BetweenLoadAndCacheInsert,
        Finish::AfterSelect,
    ] {
        let context = format!("{finish:?}");
        let (state, _event_rx) = test_engine_state();
        let reply = StreamingReply::new(&state);
        let conversation_id = reply.conversation_id;
        let reply_id = reply.streaming.id;

        match finish {
            Finish::BeforeLoad => {
                reply.finish();
                handle_select_conversation(&state, conversation_id, state.current_selection(None))
                    .await;
            }
            Finish::BetweenLoadAndCacheInsert => {
                reply.finish_after_next_tree_load();
                handle_select_conversation(&state, conversation_id, state.current_selection(None))
                    .await;
            }
            Finish::AfterSelect => {
                handle_select_conversation(&state, conversation_id, state.current_selection(None))
                    .await;
                reply.finish();
            }
        }

        assert!(
            state
                .after_tree_load_hook
                .lock()
                .expect("lock hook")
                .is_none(),
            "{context}: the finish must have run"
        );
        if let Some(cached) = state.cached_tree_clone(conversation_id) {
            assert_reply_complete(cached.get(reply_id), &context);
        }
        assert_next_send_keeps_reply(&state, conversation_id, reply_id, &context).await;
    }
}

fn last_loaded_tree(events: &mut crate::event_channel::CoreEventReceiver) -> Box<ConversationTree> {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            CoreEvent::ConversationLoaded { tree } => Some(tree),
            _ => None,
        })
        .last()
        .expect("ConversationLoaded emitted")
}

/// `RevealMessage` had the race of issue #481 too. All windows share one engine, so a reply
/// started in another window can finish, and be titled, while a search jump reads the chat.
#[tokio::test]
async fn reveal_cache_miss_racing_changes_from_another_window_shows_newest_content() {
    let (state, mut event_rx) = test_engine_state();
    let reply = StreamingReply::new(&state);
    let conversation_id = reply.conversation_id;
    let reply_id = reply.streaming.id;
    let hit = Message::user(conversation_id, None, "Abandoned question");
    state.store.insert_message(&hit).expect("insert hit");
    state
        .store
        .set_active_leaf(conversation_id, Some(reply_id))
        .expect("keep the reply's branch active");

    let hook_state = Arc::clone(&state);
    *state.after_tree_load_hook.lock().expect("lock hook") = Some(Box::new(move || {
        reply.finish();
        hook_state
            .store
            .rename_conversation(conversation_id, "Newest title")
            .expect("rename");
        let renamed = hook_state
            .store
            .get_conversation(conversation_id)
            .expect("renamed conversation");
        hook_state.update_cached_conversation(&renamed);
    }));

    handle_reveal_message(
        &state,
        conversation_id,
        hit.id,
        state.current_selection(None),
    )
    .await;

    assert!(
        state
            .after_tree_load_hook
            .lock()
            .expect("lock hook")
            .is_none(),
        "the changes must have happened during the jump"
    );
    let revealed = last_loaded_tree(&mut event_rx);
    assert_eq!(revealed.conversation().active_leaf, Some(hit.id));
    assert_reply_complete(revealed.get(reply_id), "revealed tree");

    // The outdated snapshot was not cached, so going back shows the finished reply and title.
    handle_switch_branch(&state, conversation_id, hit.id, -1).await;
    let shown = last_loaded_tree(&mut event_rx);
    assert_eq!(shown.conversation().active_leaf, Some(reply_id));
    assert_eq!(shown.conversation().title, "Newest title");
    assert_reply_complete(shown.get(reply_id), "after going back");
}

/// On a cache miss, a search jump must wait for a running checkpoint. Otherwise the tree it
/// caches already holds text that the checkpoint then appends a second time.
#[tokio::test]
async fn reveal_on_cache_miss_waits_for_stream_checkpoint() {
    let (state, _event_rx) = test_engine_state();
    let reply = StreamingReply::new(&state);
    let conversation_id = reply.conversation_id;
    let reply_id = reply.streaming.id;
    let persist_lock = state
        .active_stream_persist_lock(conversation_id)
        .expect("live stream");

    let checkpoint = persist_lock.lock().await;
    // A real checkpoint also writes SQLite before it updates the cache.
    state
        .store
        .append_message_content(reply_id, "MORE", None)
        .expect("checkpoint");
    let reveal_state = Arc::clone(&state);
    let user_id = reply.user_id;
    let reveal = tokio::spawn(async move {
        let selection = reveal_state.current_selection(None);
        handle_reveal_message(&reveal_state, conversation_id, user_id, selection).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!reveal.is_finished(), "the jump must wait");
    state.append_cached_message_content(conversation_id, reply_id, "MORE", None);
    drop(checkpoint);
    reveal.await.expect("reveal task");

    let cached = state
        .cached_tree_clone(conversation_id)
        .expect("tree is cached");
    assert_eq!(
        cached.get(reply_id).expect("reply").content,
        format!("{PARTIAL_REPLY}MORE")
    );
}

/// Issue #481: `ForkConversation` caches its source tree and had the same race.
#[tokio::test]
async fn fork_cache_miss_racing_stream_finish_keeps_completed_reply() {
    let (state, _event_rx) = test_engine_state();
    let reply = StreamingReply::new(&state);
    let conversation_id = reply.conversation_id;
    let reply_id = reply.streaming.id;
    let pivot_id = reply.user_id;
    reply.finish_after_next_tree_load();

    handle_fork_conversation(&state, None, conversation_id, pivot_id, None).await;

    assert!(
        state
            .after_tree_load_hook
            .lock()
            .expect("lock hook")
            .is_none(),
        "the finish must have run"
    );
    if let Some(cached) = state.cached_tree_clone(conversation_id) {
        assert_reply_complete(cached.get(reply_id), "fork source");
    }
    assert_next_send_keeps_reply(&state, conversation_id, reply_id, "fork").await;
}

/// Even when a stale tree is in the cache, Send and Stop must not cancel a reply that the
/// stream registry knows has finished.
#[tokio::test]
async fn reconciliation_restores_finished_reply_instead_of_cancelling_it() {
    for stop_first in [false, true] {
        let context = format!("stop_first={stop_first}");
        let (state, mut event_rx) = test_engine_state();
        let reply = StreamingReply::new(&state);
        let conversation_id = reply.conversation_id;
        let reply_id = reply.streaming.id;
        let stale = state.store.load_tree(conversation_id).expect("load tree");
        reply.finish();
        state.cache_tree(stale);

        if stop_first {
            reconcile_orphaned_streaming_messages(&state, conversation_id, None).await;
            while let Ok(event) = event_rx.try_recv() {
                assert!(
                    !matches!(
                        event,
                        CoreEvent::StreamFinished {
                            status: MessageStatus::Cancelled,
                            ..
                        }
                    ),
                    "{context}: a finished reply must not be reported as cancelled"
                );
            }
            let stored = state.store.load_tree(conversation_id).expect("reload");
            assert_reply_complete(stored.get(reply_id), &context);
        }
        assert_next_send_keeps_reply(&state, conversation_id, reply_id, &context).await;
    }
}

/// The reply can quote text from outside, so a copy of it must not lose that mark.
#[tokio::test]
async fn a_finished_reply_laid_over_an_older_tree_keeps_its_outside_origins() {
    let (state, mut event_rx) = test_engine_state();
    let mut reply = StreamingReply::new(&state);
    let conversation_id = reply.conversation_id;
    let reply_id = reply.streaming.id;
    let stale = state.store.load_tree(conversation_id).expect("load tree");
    reply.streaming.add_outside_origin(TextOrigin::WebPage);
    reply.finish();

    let mut overlaid = stale.clone();
    state.overlay_live_stream_onto_tree(conversation_id, &mut overlaid);
    state.overlay_and_emit_selected_conversation(
        stale,
        conversation_id,
        state.current_selection(None),
        0,
    );
    let mut shown = None;
    while let Ok(event) = event_rx.try_recv() {
        if let CoreEvent::ConversationLoaded { tree } = event {
            shown = Some(*tree);
        }
    }
    for tree in [overlaid, shown.expect("tree shown")] {
        let message = tree.get(reply_id);
        assert_reply_complete(message, "overlay");
        assert_eq!(
            message.unwrap().outside_origins,
            Some(vec![TextOrigin::WebPage])
        );
    }
}

/// A tree changed by its own task (as in compaction) that loses the race must also evict the
/// older cached entry, which lacks the change already written to SQLite.
#[test]
fn rejected_tree_insert_drops_outdated_cache_entry() {
    let (state, _event_rx) = test_engine_state();
    let tree = ConversationTree::new(Conversation::new("Versioned"));
    let conversation_id = tree.conversation().id;
    state.cache_tree(tree.clone());

    // An unchanged conversation keeps its tree.
    let stamp = state.tree_cache_stamp(conversation_id);
    state.cache_loaded_tree_if_fresh(tree.clone(), stamp);
    assert!(state.cached_tree_clone(conversation_id).is_some());

    // A change to another conversation does not matter.
    state.append_cached_message_content(ConversationId::new(), MessageId::new(), "x", None);
    state.cache_loaded_tree_if_fresh(tree.clone(), stamp);
    assert!(state.cached_tree_clone(conversation_id).is_some());

    state.append_cached_message_content(conversation_id, MessageId::new(), "x", None);
    state.cache_loaded_tree_if_fresh(tree, stamp);
    assert!(state.cached_tree_clone(conversation_id).is_none());
}

#[test]
fn embedding_refusals_are_told_apart_from_unavailable_endpoints() {
    use shale_providers::ProviderError;
    use shale_store::EmbedError;

    let http = |status| ProviderError::Http {
        status,
        message: "failed".into(),
    };
    for refused in [
        http(400),
        http(413),
        http(500),
        ProviderError::ContextLength {
            message: "context_length_exceeded".into(),
        },
        ProviderError::Protocol("empty embedding".into()),
    ] {
        let error = super::knowledge::embed_error(&refused);
        assert!(matches!(error, EmbedError::Rejected(_)), "{refused:?}");
    }
    for unavailable in [
        ProviderError::Network("request timed out".into()),
        ProviderError::Network("connection refused".into()),
        http(503),
        ProviderError::RateLimit {
            retry_after_secs: None,
            message: "slow down".into(),
        },
    ] {
        let error = super::knowledge::embed_error(&unavailable);
        assert!(
            matches!(error, EmbedError::Unavailable(_)),
            "{unavailable:?}"
        );
    }
}

/// Every way a tree leaves the cache must also give back its bytes. Otherwise the total
/// drifts up until the budget only leaves room for one tree.
#[test]
fn tree_cache_byte_total_returns_to_zero_when_trees_leave() {
    let (state, _event_rx) = test_engine_state();
    let total_bytes = || state.tree_cache.lock().expect("lock cache").total_bytes();
    let (conversation_id, message_id, tree) = make_sized_tree("Accounted", 64 * 1024);

    // Refused insert: the conversation changed after the stamp was taken.
    let stamp = state.tree_cache_stamp(conversation_id);
    state.cache_tree(tree.clone());
    assert_eq!(total_bytes(), estimate_tree_bytes(&tree));
    state.append_cached_message_content(conversation_id, message_id, "x", None);
    state.cache_loaded_tree_if_fresh(tree.clone(), stamp);
    assert!(state.cached_tree_clone(conversation_id).is_none());
    assert_eq!(total_bytes(), 0, "refused insert");

    state.cache_tree(tree.clone());
    assert!(state.take_cached_tree(conversation_id).0.is_some());
    assert_eq!(total_bytes(), 0, "take");

    state.cache_tree(tree.clone());
    state.invalidate_cached_tree(conversation_id);
    assert_eq!(total_bytes(), 0, "remove");

    state.cache_tree(tree.clone());
    state.set_cached_active_branch(conversation_id, MessageId::new());
    assert!(state.cached_tree_clone(conversation_id).is_none());
    assert_eq!(total_bytes(), 0, "unknown branch");

    state.cache_tree(tree);
    state.clear_tree_cache();
    assert_eq!(total_bytes(), 0, "clear");
}

/// Evicting a tree must not forget that it changed, or a tree read before the change
/// could be cached again (issue #481).
#[test]
fn eviction_keeps_the_conversation_version() {
    let (state, _event_rx) = test_engine_state();
    let (conversation_id, message_id, stale) = make_sized_tree("Evicted", 1024);
    let stamp = state.tree_cache_stamp(conversation_id);
    state.cache_tree(stale.clone());
    state.append_cached_message_content(conversation_id, message_id, "newer", None);

    let (_, _, oversized) = make_sized_tree("Oversized", MAX_CACHED_TREE_BYTES);
    state.cache_tree(oversized);
    assert!(state.cached_tree_clone(conversation_id).is_none());

    state.cache_loaded_tree_if_fresh(stale, stamp);
    assert!(state.cached_tree_clone(conversation_id).is_none());
}

/// The branch that was viewed below another branch must be the same after a tree is evicted.
#[tokio::test]
async fn eviction_keeps_the_last_viewed_nested_branch() {
    let (state, _event_rx) = test_engine_state();
    let conversation = Conversation::new("Nested branches");
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let started_at = chrono::Utc::now();
    let mut add = |parent, text: &str| {
        let mut message = Message::user(conversation_id, parent, text);
        // Distinct times keep the sibling order the same after a reload.
        message.created_at = started_at + chrono::Duration::seconds(tree.len() as i64);
        tree.insert_message(message).expect("insert message")
    };
    let root = add(None, "root");
    let first = add(Some(root), "first");
    let viewed = add(Some(first), "first, older reply");
    let newest = add(Some(first), "first, newest reply");
    let second = add(Some(root), "second");
    state.store.save_tree(&tree).expect("save tree");
    state.cache_tree(tree);

    let evict = || {
        let (oversized_id, _, oversized) = make_sized_tree("Oversized", MAX_CACHED_TREE_BYTES);
        // The window moves on to it, so the chat with the branches may be dropped.
        state.mark_conversation_shown(None, oversized_id);
        state.cache_tree(oversized);
        assert!(state.cached_tree_clone(conversation_id).is_none());
    };
    let active_leaf = || {
        let stored = state.store.get_conversation(conversation_id);
        stored.expect("load conversation").active_leaf
    };

    handle_select_branch_node(&state, conversation_id, viewed).await;
    handle_select_branch_node(&state, conversation_id, second).await;

    // The branch switch itself reads the evicted tree.
    evict();
    handle_switch_branch(&state, conversation_id, second, -1).await;
    assert_eq!(active_leaf(), Some(viewed));

    // The chat is opened again first, and the switch then uses the cached tree.
    handle_select_branch_node(&state, conversation_id, second).await;
    evict();
    let selection = state.begin_selection(None);
    handle_select_conversation(&state, conversation_id, selection).await;
    handle_switch_branch(&state, conversation_id, second, -1).await;
    assert_eq!(active_leaf(), Some(viewed));

    // A later choice replaces the remembered one.
    handle_select_branch_node(&state, conversation_id, newest).await;
    handle_select_branch_node(&state, conversation_id, second).await;
    evict();
    handle_switch_branch(&state, conversation_id, second, -1).await;
    assert_eq!(active_leaf(), Some(newest));
}

/// Tool payloads are often the largest part of a message, so the byte budget must see them.
#[test]
fn tree_byte_estimate_counts_tool_call_payloads() {
    const PAYLOAD_BYTES: usize = 50 * 1024;
    let estimate_with = |edit: &dyn Fn(&mut ToolCallRecord)| {
        let (_, message_id, mut tree) = make_sized_tree("Tools", 16);
        let mut call = ToolCallRecord::pending("server", "tool", serde_json::Value::Null);
        call.output = Some(ToolCallOutput {
            content: String::new(),
            is_error: false,
            structured_content: None,
            parts: Vec::new(),
        });
        edit(&mut call);
        tree.get_mut(message_id).expect("message").tool_calls = vec![call];
        estimate_tree_bytes(&tree)
    };
    let payload = || serde_json::json!({ "items": ["x".repeat(PAYLOAD_BYTES)] });
    let baseline = estimate_with(&|_| {});

    let arguments = estimate_with(&|call| call.arguments = payload());
    let provider_state = estimate_with(&|call| call.provider_state = Some(payload()));
    let structured_content = estimate_with(&|call| {
        call.output.as_mut().expect("output").structured_content = Some(payload());
    });
    for (field, estimate) in [
        ("arguments", arguments),
        ("provider_state", provider_state),
        ("structured_content", structured_content),
    ] {
        assert!(estimate >= baseline + PAYLOAD_BYTES, "{field} not counted");
    }
}

/// The background title may replace only default or derived titles, also when the tree is
/// not cached and the manual-rename set is empty, as after a restart.
#[tokio::test]
async fn background_auto_title_keeps_user_titles_when_tree_is_not_cached() {
    const PROMPT: &str = "Please explain how lifetimes work in Rust closures";
    // (stored title, title the user types while the model answers, expected title)
    let cases = [
        ("My own title", None, "My own title"),
        ("New Chat", Some("Typed meanwhile"), "Typed meanwhile"),
        // The mock provider answers "ok", which proves that refinement really ran.
        ("New Chat", None, "ok"),
    ];
    for (stored_title, typed_meanwhile, expected) in cases {
        let (state, _event_rx) = test_engine_state();
        let conversation = Conversation::new(stored_title);
        let conversation_id = conversation.id;
        state
            .store
            .create_conversation(&conversation)
            .expect("create conversation");
        let prompt = Message::user(conversation_id, None, PROMPT);
        let answer = Message::assistant(
            conversation_id,
            Some(prompt.id),
            ProviderKind::OpenAiCompatible,
            "mock-model",
            "An answer",
            MessageStatus::Complete,
        );
        state
            .store
            .insert_messages(&[prompt.clone(), answer.clone()])
            .expect("insert messages");
        assert!(state.cached_tree_clone(conversation_id).is_none());

        let store = Arc::clone(&state.store);
        let provider = capture_next_chat_request_then(&state, move || {
            if let Some(title) = typed_meanwhile {
                store
                    .rename_conversation(conversation_id, title)
                    .expect("rename conversation");
            }
        })
        .await;
        let answered_by = state
            .resolve_provider_client(None, ProviderKind::OpenAiCompatible, false)
            .await
            .expect("client");
        maybe_spawn_background_auto_title(
            Arc::clone(&state),
            conversation_id,
            answered_by,
            ProviderKind::OpenAiCompatible,
            "mock-model".into(),
            (&prompt, &answer),
            LocalRuntime::default(),
            false,
        )
        .expect("prompt is long enough to refine")
        .await
        .expect("auto-title task");
        provider.abort();

        let title = state
            .store
            .get_conversation(conversation_id)
            .expect("load conversation")
            .title;
        assert_eq!(title, expected, "stored title {stored_title:?}");
    }
}

/// Writes `tree` as a Shale export and imports it the way the settings page does.
async fn import_exported_tree(state: &Arc<EngineState>, tree: &ConversationTree) {
    let dir = tempfile::tempdir().expect("temp import dir");
    let path = dir.path().join("chat.json");
    let json = shale_store::export_conversation_json(tree).expect("export");
    std::fs::write(&path, json).expect("write export");
    let cancel = BackgroundTaskCancel::new(&state.shutdown);
    handle_import_auto(state, path.to_string_lossy().into_owned(), None, cancel).await;
}

/// A second run skips the chats that are saved, so what the first run left out must be
/// reported even when it fails.
#[tokio::test]
async fn interrupted_chatgpt_import_reports_what_was_kept_and_left_out() {
    let (state, mut event_rx) = test_engine_state();
    let conversation = serde_json::json!({
        "conversation_id": "kept",
        "mapping": { "node": { "parent": null, "children": [], "message": {
            "author": { "role": "user" },
            "content": { "content_type": "text", "parts": ["Hello"] }
        }}}
    });
    let dir = tempfile::tempdir().expect("temp import dir");
    let path = dir.path().join("conversations.json");
    // Puts the damage behind the part of the file that is read to detect the format.
    let padding = " ".repeat(shale_store::FORMAT_SNIFF_PREFIX_BYTES);
    std::fs::write(&path, format!("[{conversation}, 7,{padding}{{\"cut")).expect("write export");
    let cancel = BackgroundTaskCancel::new(&state.shutdown);
    handle_import_auto(&state, path.to_string_lossy().into_owned(), None, cancel).await;

    let (mut summary, mut error) = (None, None);
    while let Ok(event) = event_rx.try_recv() {
        match event {
            CoreEvent::ImportCompleted { summary: partial } => summary = Some(partial),
            CoreEvent::Notification { title, message, .. } if title == "Import Failed" => {
                error = Some(message);
            }
            _ => {}
        }
    }
    let summary = summary.expect("the partial result is shown");
    assert_eq!((summary.conversations_imported, summary.skipped), (1, 1));
    assert!(summary.warnings[0].starts_with("the import stopped early: "));
    assert_eq!(
        summary.warnings[1],
        "skipped malformed ChatGPT conversation entry"
    );
    let error = error.expect("the failure is shown");
    assert!(error.contains("1 conversation imported before the error was kept"));
}

/// An imported copy of a deleted chat has the same IDs, so whatever the deleted chat left
/// running must stay locked out once the deletion mark is gone (#563).
#[tokio::test]
async fn deleted_chat_imported_again_opens_and_ignores_late_writes_of_the_old_one() {
    let (state, mut event_rx) = test_engine_state();
    let reply = StreamingReply::new(&state);
    let conversation_id = reply.conversation_id;
    let reply_id = reply.streaming.id;
    let exported = state.store.load_tree(conversation_id).expect("load");
    let stale_stamp = state.tree_cache_stamp(conversation_id);

    let still_deleted = ConversationTree::new(Conversation::new("Not in the file"));
    let still_deleted_id = still_deleted.conversation().id;
    state.store.save_tree(&still_deleted).expect("save");
    handle_delete_conversation(&state, still_deleted_id).await;

    // The mock stream never reports that it stopped, so the deletion gives up on it.
    handle_delete_conversation(&state, conversation_id).await;
    assert!(state.is_conversation_deleted(conversation_id));
    import_exported_tree(&state, &exported).await;

    // Late events, writes and snapshots of the deleted chat.
    while event_rx.try_recv().is_ok() {}
    assert!(!state.record_stream_delta_and_emit(conversation_id, reply_id, "late".into(), None));
    let mut late = reply.streaming.clone();
    late.content = FULL_REPLY.into();
    finalize_cancelled(
        &state,
        &mut late,
        None,
        &TurnProgress::new(None),
        &reply.suppress,
        &AsyncMutex::new(()),
    )
    .await;
    state.flush_dirty_active_streams().await;
    state.cache_loaded_tree_if_fresh(exported, stale_stamp);
    // Only the spending totals may change: the old stream was billed.
    while let Ok(event) = event_rx.try_recv() {
        assert!(
            matches!(
                event,
                CoreEvent::CostSummaryUpdated { .. }
                    | CoreEvent::UsageByDayUpdated { .. }
                    | CoreEvent::RatingSummaryUpdated { .. }
            ),
            "{event:?}"
        );
    }

    // The copy has the same IDs, marked as imported.
    let reply_id = reply_id.to_foreign();
    handle_select_conversation(
        &state,
        conversation_id.to_foreign(),
        state.current_selection(None),
    )
    .await;
    // Rating summaries are recomputed asynchronously on another task (from the
    // deletions above) and may arrive ahead of ConversationLoaded.
    let tree = loop {
        match event_rx.try_recv() {
            Ok(CoreEvent::RatingSummaryUpdated { .. }) => {}
            Ok(CoreEvent::ConversationLoaded { tree }) => break tree,
            other => panic!("the imported chat must open, got {other:?}"),
        }
    };
    let shown = tree.get(reply_id).expect("imported reply");
    assert_eq!(shown.status, MessageStatus::Cancelled);
    assert_eq!(shown.content, PARTIAL_REPLY);
    let stored = state.store.get_message(reply_id).expect("stored reply");
    assert_eq!(stored.content, PARTIAL_REPLY);

    // A deleted chat that the file does not hold stays deleted.
    assert!(state.is_conversation_deleted(still_deleted_id));
    state.cache_tree(still_deleted);
    assert!(state.cached_tree_clone(still_deleted_id).is_none());
    assert!(state.store.get_conversation(still_deleted_id).is_err());
}

#[tokio::test]
async fn import_auto_dispatches_rating_summary_only_when_ratings_are_persisted() {
    use shale_core::{CostPeriod, ModelRatings, ReplyRating, Thumb};

    let (state, mut event_rx) = test_engine_state();
    let flush_ratings_lane = |state: &Arc<EngineState>| {
        let (tx, rx) = tokio::sync::oneshot::channel();
        state.enqueue_lane(super::scheduler::LaneKey::Ratings, async move {
            let _ = tx.send(());
        });
        rx
    };

    // 1. Rating-less Shale JSON import must not emit RatingSummaryUpdated.
    let mut unrated_tree = ConversationTree::new(Conversation::new("Unrated"));
    let unrated_conv_id = unrated_tree.conversation().id;
    let q1 = unrated_tree
        .insert_message(Message::user(unrated_conv_id, None, "Hello"))
        .expect("insert q1");
    unrated_tree
        .insert_message(Message::assistant(
            unrated_conv_id,
            Some(q1),
            ProviderKind::OpenAi,
            "gpt-4o",
            "Hi there",
            MessageStatus::Complete,
        ))
        .expect("insert a1");
    import_exported_tree(&state, &unrated_tree).await;
    flush_ratings_lane(&state)
        .await
        .expect("ratings lane flushed");
    while let Ok(event) = event_rx.try_recv() {
        assert!(
            !matches!(event, CoreEvent::RatingSummaryUpdated { .. }),
            "rating-less Shale JSON import must not emit RatingSummaryUpdated: {event:?}"
        );
    }

    // 2. Non-ShaleJson import (Markdown) must not emit RatingSummaryUpdated.
    let dir = tempfile::tempdir().expect("temp dir");
    let md_path = dir.path().join("chat.md");
    std::fs::write(
        &md_path,
        "# Plain Chat\n\n## User\nHi\n\n## Assistant\nHello\n",
    )
    .expect("write markdown");
    handle_import_auto(
        &state,
        md_path.to_string_lossy().into_owned(),
        None,
        BackgroundTaskCancel::new(&state.shutdown),
    )
    .await;
    flush_ratings_lane(&state)
        .await
        .expect("ratings lane flushed");
    while let Ok(event) = event_rx.try_recv() {
        assert!(
            !matches!(event, CoreEvent::RatingSummaryUpdated { .. }),
            "non-ShaleJson import must not emit RatingSummaryUpdated: {event:?}"
        );
    }

    // 3. Pre-write error (missing path) must not emit RatingSummaryUpdated.
    let missing_path = dir.path().join("missing.json");
    handle_import_auto(
        &state,
        missing_path.to_string_lossy().into_owned(),
        None,
        BackgroundTaskCancel::new(&state.shutdown),
    )
    .await;
    flush_ratings_lane(&state)
        .await
        .expect("ratings lane flushed");
    while let Ok(event) = event_rx.try_recv() {
        assert!(
            !matches!(event, CoreEvent::RatingSummaryUpdated { .. }),
            "failed import must not emit RatingSummaryUpdated: {event:?}"
        );
    }

    // 4. Rated Shale JSON import MUST emit RatingSummaryUpdated with the persisted rating.
    let mut rated_tree = ConversationTree::new(Conversation::new("Rated"));
    let rated_conv_id = rated_tree.conversation().id;
    let q2 = rated_tree
        .insert_message(Message::user(rated_conv_id, None, "Question"))
        .expect("insert q2");
    let a2 = rated_tree
        .insert_message(Message::assistant(
            rated_conv_id,
            Some(q2),
            ProviderKind::OpenAi,
            "gpt-4o",
            "Answer",
            MessageStatus::Complete,
        ))
        .expect("insert a2");
    rated_tree.set_rating(a2, Some(ReplyRating::new(Thumb::Up, Some("Helpful"))));
    import_exported_tree(&state, &rated_tree).await;
    flush_ratings_lane(&state)
        .await
        .expect("ratings lane flushed");
    let mut all_time_models = None;
    while let Ok(event) = event_rx.try_recv() {
        if let CoreEvent::RatingSummaryUpdated {
            period: CostPeriod::AllTime,
            by_model,
        } = event
        {
            all_time_models = Some(by_model);
        }
    }
    assert_eq!(
        all_time_models,
        Some(vec![ModelRatings {
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            up: 1,
            down: 0,
        }])
    );
}

#[tokio::test]
async fn background_title_of_a_deleted_chat_does_not_rename_its_imported_copy() {
    let (state, _event_rx) = test_engine_state();
    state
        .preferences
        .lock()
        .expect("lock preferences")
        .auto_title_mode = AutoTitleMode::ActiveModel;
    let mut tree = ConversationTree::new(Conversation::new("New Chat"));
    let conversation_id = tree.conversation().id;
    let prompt = Message::user(
        conversation_id,
        None,
        "Please explain how the borrow checker works",
    );
    let answer = Message::assistant(
        conversation_id,
        Some(prompt.id),
        ProviderKind::OpenAiCompatible,
        "mock-model",
        "It tracks references.",
        MessageStatus::Complete,
    );
    for message in [&prompt, &answer] {
        tree.insert_message(message.clone())
            .expect("insert message");
    }
    state.store.save_tree(&tree).expect("save");

    let title_request = capture_next_chat_request(&state).await;
    let answered_by = state
        .resolve_provider_client(None, ProviderKind::OpenAiCompatible, false)
        .await
        .expect("client");
    let start_title_task = |id: ConversationId, prompt: &Message, answer: &Message| {
        maybe_spawn_background_auto_title(
            Arc::clone(&state),
            id,
            answered_by.clone(),
            ProviderKind::OpenAiCompatible,
            "mock-model".into(),
            (prompt, answer),
            LocalRuntime::default(),
            false,
        );
    };
    start_title_task(conversation_id, &prompt, &answer);
    handle_delete_conversation(&state, conversation_id).await;
    import_exported_tree(&state, &tree).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!title_request.is_finished(), "the old task must give up");

    // The imported chat gets a title like any other chat.
    let imported_id = conversation_id.to_foreign();
    let stored = |id: MessageId| state.store.get_message(id.to_foreign()).expect("copy");
    start_title_task(imported_id, &stored(prompt.id), &stored(answer.id));
    tokio::time::timeout(Duration::from_secs(10), async {
        while state
            .store
            .get_conversation(imported_id)
            .expect("imported chat")
            .title
            == "New Chat"
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("title of the imported chat in time");
}

/// Engine state after a start with one saved `srv::danger_tool` grant.
fn engine_state_with_saved_grant() -> (Arc<EngineState>, CoreEventReceiver) {
    let (state, rx) = test_engine_state();
    let schema = serde_json::json!({"type": "object"});
    let preferences = AppPreferences {
        always_allow_tools: vec!["srv::danger_tool".into()],
        always_allow_schema_fingerprints: [(
            "srv::danger_tool".to_owned(),
            saved_grant_fingerprint(&schema),
        )]
        .into(),
        ..AppPreferences::default()
    };
    state
        .store
        .set_setting_json(PREFERENCES_SETTING_KEY, &preferences)
        .expect("save preferences");
    state.set_cached_preferences(&preferences);
    *state.saved_always_allow.lock().unwrap() = SavedAlwaysAllow::from_preferences(&preferences);
    state
        .mcp
        .gate()
        .allow_tool_always("srv", "danger_tool", Some(schema));
    assert_eq!(
        state.mcp.always_allowed_canonical_keys(),
        ["srv::danger_tool"]
    );
    (state, rx)
}

/// Asserts that nothing grants a tool: not the stored row, not the approval gate and
/// not the last preferences sent to the UI, which are returned.
fn assert_no_always_allow_grant(state: &EngineState, rx: &mut CoreEventReceiver) -> AppPreferences {
    let stored: AppPreferences = state
        .store
        .get_setting_json(PREFERENCES_SETTING_KEY)
        .expect("read preferences")
        .expect("preferences exist");
    assert!(stored.always_allow_tools.is_empty());
    assert!(state.mcp.always_allowed_canonical_keys().is_empty());

    let mut shown = None;
    while let Ok(event) = rx.try_recv() {
        if let CoreEvent::PreferencesLoaded { preferences } = event {
            shown = Some(preferences);
        }
    }
    let shown = shown.expect("PreferencesLoaded event");
    assert!(shown.always_allow_tools.is_empty());
    shown
}

#[tokio::test]
async fn budget_change_does_not_restore_a_revoked_always_allow_grant() {
    let (state, mut rx) = engine_state_with_saved_grant();
    handle_set_tool_always_allow(&state, "srv".into(), "danger_tool".into(), false, None).await;
    assert_no_always_allow_grant(&state, &mut rx);

    handle_update_monthly_budget(&state, 42.0, Some(70.0), Some(true)).await;
    let shown = assert_no_always_allow_grant(&state, &mut rx);
    assert_eq!(shown.monthly_budget_usd, 42.0);
    assert_eq!(shown.budget_warning_pct, 70.0);
    assert!(shown.confirm_over_budget_send);
}

#[tokio::test]
async fn budget_change_does_not_restore_grants_of_a_removed_server() {
    let (state, mut rx) = engine_state_with_saved_grant();
    handle_delete_mcp_server(&state, "srv".into()).await;
    assert_no_always_allow_grant(&state, &mut rx);

    handle_update_monthly_budget(&state, 42.0, None, None).await;
    assert_no_always_allow_grant(&state, &mut rx);
}

#[test]
fn select_provider_config_rejects_an_instance_of_another_kind() {
    let hosted = ProviderConfig::for_kind(ProviderKind::Anthropic);
    let local = ProviderConfig::for_kind(ProviderKind::Ollama);
    let remote = ProviderConfig {
        base_url: "https://ollama.example.com".into(),
        ..ProviderConfig::for_kind(ProviderKind::Ollama)
    };

    let configs = [hosted.clone(), remote];
    let err = select_provider_config(&configs, Some(hosted.id), ProviderKind::Ollama)
        .expect_err("a hosted instance must not serve a request for a local model");
    assert!(err.to_string().contains("nothing was sent"), "{err}");

    let configs = [hosted.clone(), local.clone()];
    let (_, chosen) = select_provider_config(&configs, Some(hosted.id), ProviderKind::Ollama)
        .expect("the only local instance");
    assert_eq!(chosen.id, local.id);
    let err = select_provider_config(&configs, Some(ProviderId::UNRESOLVED), ProviderKind::Ollama)
        .expect_err("an undecided instance must not be routed by kind");
    assert!(err.to_string().contains("nothing was sent"), "{err}");

    let (_, chosen) = select_provider_config(&configs, Some(local.id), ProviderKind::Ollama)
        .expect("matching instance");
    assert_eq!(chosen.id, local.id);
}

/// Every user-facing stream must take its response-header deadline from
/// preferences, so a server that accepts and never answers ends each one.
#[tokio::test]
async fn silent_server_ends_chat_arena_and_quick_ask_at_the_preferred_header_deadline() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");
    let server = tokio::spawn(async move {
        // Hold every socket open without ever writing to it.
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            held.push(sock);
        }
    });

    let (state, mut rx) = test_engine_state();
    let mut cfg = ProviderConfig::for_kind(ProviderKind::LmStudio);
    cfg.base_url = format!("http://{addr}/v1");
    cfg.enabled = true;
    state
        .store
        .upsert_provider_config(&cfg)
        .expect("save provider");
    // Below the range `sanitize` accepts, so that the test stays fast.
    state.set_cached_preferences(&AppPreferences {
        response_header_timeout_secs: 1,
        ..AppPreferences::default()
    });

    let conversation = Conversation::new("Silent server");
    let conversation_id = conversation.id;
    state
        .store
        .create_conversation(&conversation)
        .expect("create conversation");
    super::turns::handle_send_message(
        &state,
        super::turns::SendMessageParams {
            send_id: 0,
            conversation_id,
            parent_id: None,
            content: "ping".into(),
            attachments: Vec::new(),
            provider_id: Some(cfg.id),
            provider: cfg.kind,
            model_id: "local".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            tool_scope: state.request_tool_scope(shale_core::ActivePreset::None),
        },
    )
    .await;
    super::arena::handle_run_arena(
        &state,
        shale_core::WindowId::new(),
        "ping".into(),
        vec![shale_core::ArenaTarget {
            provider_id: Some(cfg.id),
            provider_kind: cfg.kind,
            model_id: "local".into(),
            params: ModelParams::default(),
        }],
        None,
        &[],
    )
    .await;
    super::quick_ask::dispatch_run_quick_ask(
        &state,
        super::quick_ask::QuickAskStreamRequest {
            window_id: WindowId::new(),
            request_id: 7,
            prompt: "ping".into(),
            provider_id: Some(cfg.id),
            provider: cfg.kind,
            model_id: "local".into(),
            params: ModelParams::default(),
        },
    );

    let (mut chat, mut arena, mut quick_ask) = (None, None, None);
    tokio::time::timeout(Duration::from_secs(20), async {
        while chat.is_none() || arena.is_none() || quick_ask.is_none() {
            match rx.recv().await.expect("event channel open") {
                CoreEvent::StreamError { error, .. } => chat = Some(error),
                CoreEvent::ArenaColumnFinished { status, .. } => {
                    arena = Some(format!("{status:?}"))
                }
                CoreEvent::QuickAskError { error, .. } => quick_ask = Some(error),
                _ => {}
            }
        }
    })
    .await
    .expect("a stream ignored the preferred header deadline");
    for error in [chat, arena, quick_ask].into_iter().flatten() {
        assert!(
            error.contains("no response headers within 1s"),
            "unexpected error: {error}"
        );
        assert!(
            error.contains("Wait for a model server to respond")
                && error.contains("Settings → General"),
            "the error must say where to raise the limit: {error}"
        );
    }
    server.abort();
}

#[tokio::test]
async fn url_context_with_little_text_is_attached_and_warned_about() {
    let (state, mut rx) = test_engine_state();
    let source_url = "https://example.com/app".to_owned();
    let window_id = WindowId::new();
    let mut fetched = shale_providers::FetchedUrlContext {
        url: source_url.clone(),
        label: "example.com/app".into(),
        content: "App".into(),
        size_bytes: 3,
        truncated: false,
        warning: Some("little readable text".into()),
    };

    super::attachments::publish_url_context(&state, window_id, fetched.clone(), source_url.clone());
    let Ok(CoreEvent::ContextAttachmentReady {
        window_id: target,
        attachment,
        source_url: emitted_url,
        ..
    }) = rx.try_recv()
    else {
        panic!("the page must be attached");
    };
    assert_eq!(target, window_id);
    assert_eq!(emitted_url.as_deref(), Some(source_url.as_str()));
    // The rest of the address can be a secret link, so only the host is kept.
    assert_eq!(attachment.path.as_deref(), Some("https://example.com"));
    assert_eq!(attachment.name, "example.com/…");
    assert!(matches!(
        rx.try_recv(),
        Ok(CoreEvent::WindowNotification { window_id: target, level: NotificationLevel::Warning, message, .. })
            if target == window_id && message == "little readable text"
    ));

    fetched.warning = None;
    super::attachments::publish_url_context(&state, window_id, fetched, source_url);
    assert!(matches!(
        rx.try_recv(),
        Ok(CoreEvent::ContextAttachmentReady { .. })
    ));
    assert!(
        rx.try_recv().is_err(),
        "a normal page must not raise a notification"
    );
}

#[test]
fn fast_model_titles_use_current_models_with_room_for_reasoning() {
    for (provider, model) in [
        (
            ProviderKind::Anthropic,
            shale_core::DEFAULT_ANTHROPIC_FAST_MODEL_ID,
        ),
        (
            ProviderKind::OpenAi,
            shale_core::DEFAULT_OPENAI_FAST_MODEL_ID,
        ),
        (
            ProviderKind::Google,
            shale_core::DEFAULT_GOOGLE_FAST_MODEL_ID,
        ),
    ] {
        assert_eq!(
            AutoTitleMode::FastModel.title_model_id(provider, "active-model"),
            model
        );
        // Reasoning counts against the cap, so the 24 tokens that fit a bare title could
        // run out before any title text.
        let params = title_request_params(AutoTitleMode::FastModel, provider);
        assert!(params.max_tokens.is_some_and(|cap| cap >= 1_024));
        assert!(!matches!(
            params.reasoning_effort,
            Some(ReasoningEffort::Medium | ReasoningEffort::High)
        ));
    }

    // Providers without a fast model keep the user's model and the tight cap.
    assert_eq!(
        AutoTitleMode::FastModel.title_model_id(ProviderKind::OpenAiCompatible, "active-model"),
        "active-model"
    );
    for (mode, provider) in [
        (AutoTitleMode::FastModel, ProviderKind::OpenAiCompatible),
        (AutoTitleMode::ActiveModel, ProviderKind::OpenAi),
    ] {
        assert_eq!(title_request_params(mode, provider).max_tokens, Some(24));
    }
}

/// The quick-add cards in `shale-ui` repeat each preset's default model because that crate
/// cannot depend on `shale-providers`, so check here that the two lists agree.
#[test]
fn ui_preset_cards_match_provider_preset_defaults() {
    for card in shale_ui::BUILTIN_PROVIDER_PRESETS {
        let preset = shale_providers::find_provider_preset(card.id)
            .unwrap_or_else(|| panic!("no provider preset for card {}", card.id));
        assert_eq!(
            card.default_model, preset.default_models[0].id,
            "{}",
            card.id
        );
        assert_eq!(card.base_url, preset.base_url, "{}", card.id);
    }
}

/// Refreshing the curated list must not rewrite a model the user already chose, even one
/// that the provider has retired: enterprise Groq accounts can still call this id.
#[tokio::test]
async fn reinstalling_a_preset_keeps_the_users_saved_model_choice() {
    let (state, _events) = test_engine_state();
    let chosen = "llama-3.3-70b-versatile";
    let saved = AssistantPreset {
        id: PresetId::new(),
        name: "My Groq assistant".into(),
        description: String::new(),
        icon: String::new(),
        system_prompt: "Be brief.".into(),
        default_provider: Some(ProviderKind::OpenAiCompatible),
        default_instance: None,
        default_model: Some(chosen.into()),
        default_params: ModelParams::default(),
        enabled_mcp_servers: Vec::new(),
        fallback: Vec::new(),
        hotkey_slot: None,
    };
    state.store.upsert_preset(&saved).expect("save preset");

    handle_install_provider_preset(&state, "groq".into()).await;
    let installed = state.store.list_provider_configs().expect("configs");
    handle_install_provider_preset(&state, "groq".into()).await;

    let presets = state.store.list_presets().expect("presets");
    let reloaded = presets.iter().find(|p| p.id == saved.id).expect("kept");
    assert_eq!(reloaded.default_model.as_deref(), Some(chosen));
    // The provider row is reused, so conversations stay attached to the same provider.
    let reinstalled = state.store.list_provider_configs().expect("configs");
    assert_eq!(reinstalled, installed);
}

#[tokio::test]
async fn live_spend_total_prices_a_tool_loop_like_the_stored_message() {
    let (state, mut event_rx) = test_engine_state();
    let conversation = Conversation::new("Tool loop spend");
    state
        .store
        .create_conversation(&conversation)
        .expect("create conversation");
    *state.active_cost_period.lock().expect("period") = CostPeriod::Last30Days;
    // Fill the summary cache so the next update is incremental.
    state
        .emit_cost_summary_for_period(CostPeriod::Last30Days)
        .await;
    while event_rx.try_recv().is_ok() {}

    // Two 200k-token requests: neither reaches gpt-6.2-sol's 272k long-prompt threshold.
    let mut turn = Message::assistant(
        conversation.id,
        None,
        ProviderKind::OpenAi,
        "gpt-6.2-sol",
        "done",
        MessageStatus::Complete,
    );
    let mut call = shale_core::ToolCallRecord::pending("fs", "read", serde_json::json!({}));
    call.round_index = Some(0);
    turn.tool_calls.push(call);
    turn.usage = Some(TokenUsage {
        input_tokens: 400_000,
        output_tokens: 1_000,
        ..TokenUsage::default()
    });
    state.store.insert_message(&turn).expect("insert turn");
    state
        .record_message_cost(&turn, RunUsage::WholeMessage)
        .await;

    let live = loop {
        match event_rx.recv().await.expect("cost update") {
            CoreEvent::CostSummaryUpdated { summary, .. } => break summary,
            _ => continue,
        }
    };
    assert!(
        (live.total_cost_usd - 0.81).abs() < 1e-9,
        "got {}",
        live.total_cost_usd
    );
    let stored = state.store.compute_cost_summary().expect("stored summary");
    assert!((live.total_cost_usd - stored.total_cost_usd).abs() < 1e-9);
}

/// The live totals must match what the ledger says after a restart: each request is
/// priced at the rates of its own date and counted only in the periods it falls into.
#[tokio::test]
async fn live_totals_price_and_place_requests_by_their_own_date() {
    let (state, _events) = test_engine_state();
    let change = Utc
        .with_ymd_and_hms(2026, 12, 1, 0, 0, 0)
        .single()
        .expect("valid UTC date");
    let last_month = CostPeriod::ThisMonth
        .since(Utc::now())
        .expect("a month has a start")
        - chrono::Duration::microseconds(1);
    state
        .emit_cost_summary_for_period(CostPeriod::AllTime)
        .await;
    *state.active_cost_period.lock().unwrap() = CostPeriod::AllTime;

    let record = |occurred_at| shale_core::UsageRecord {
        source: shale_core::UsageSource::Title,
        provider_kind: ProviderKind::Google,
        model_id: "gemini-2.5-pro".into(),
        occurred_at,
        usage: TokenUsage {
            input_tokens: 1_000_000,
            ..TokenUsage::default()
        },
        generated_images: 0,
        cost_usd: None,
        pricing: None,
    };
    for occurred_at in [change - chrono::Duration::microseconds(1), change] {
        state.record_ledger_usage(record(occurred_at)).await;
    }
    let live = |period| {
        let cache = state.cost_cache.lock().unwrap();
        cache.as_ref().unwrap().summaries[&period].clone()
    };
    // One request at $1.25 and one at $0.75.
    assert!((live(CostPeriod::AllTime).total_cost_usd - 2.00).abs() < 1e-9);

    let this_month = live(CostPeriod::ThisMonth);
    state.record_ledger_usage(record(last_month)).await;
    assert_eq!(live(CostPeriod::ThisMonth), this_month);
    assert_eq!(live(CostPeriod::AllTime).total_requests, 3);
    assert_eq!(
        live(CostPeriod::AllTime),
        state.store.compute_cost_summary().unwrap()
    );
}

#[tokio::test]
async fn folder_turned_off_but_not_saved_stays_out_of_retrieval_and_forks() {
    let (state, mut rx) = test_engine_state();
    let dir = tempfile::tempdir().unwrap();
    let folder = state
        .store
        .add_knowledge_folder("docs", dir.path())
        .unwrap();
    let conversation = Conversation::new("Chat");
    let fork = Conversation::new("Fork");
    for c in [&conversation, &fork] {
        state.store.create_conversation(c).unwrap();
    }
    let selected = |id| state.selected_knowledge_folder_ids_blocking(id).unwrap();
    assert_eq!(selected(conversation.id), std::slice::from_ref(&folder.id));

    state.track_unsaved_knowledge_exclusion(conversation.id, folder.id.clone(), Some(false), false);
    assert!(selected(conversation.id).is_empty());
    assert_eq!(selected(fork.id), std::slice::from_ref(&folder.id));
    state.copy_unsaved_knowledge_exclusions(conversation.id, fork.id);
    assert!(selected(fork.id).is_empty());

    // The UI is told about the exclusion, so it shows what retrieval does.
    state.emit_knowledge_overrides_updated().await;
    let Some(CoreEvent::ConversationKnowledgeOverridesUpdated { overrides }) = rx.recv().await
    else {
        panic!("expected the override snapshot");
    };
    assert_eq!(overrides.len(), 2);
    assert!(overrides.iter().all(|o| !o.enabled));

    // A later choice that is saved replaces the exclusion.
    state.track_unsaved_knowledge_exclusion(conversation.id, folder.id.clone(), None, true);
    assert_eq!(selected(conversation.id), [folder.id]);
}

#[tokio::test]
async fn engine_samples_rss_only_after_a_window_asks_for_it() {
    let store = Arc::new(
        Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store"),
    );
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let config = EngineConfig {
        auto_detect_local: false,
        ..EngineConfig::default()
    };
    let (handle, _event_rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, config);
    let mut rss_rx = handle.subscribe_rss();
    assert!(!handle.is_rss_polling_active());

    handle.rss_telemetry_control().activate_and_refresh();
    assert!(handle.is_rss_polling_active());
    tokio::time::timeout(Duration::from_secs(20), rss_rx.changed())
        .await
        .expect("activation must publish a reading")
        .unwrap();
    let snapshot = *rss_rx.borrow_and_update();
    assert_eq!(
        snapshot.seq, 1,
        "nothing may be published before activation"
    );
    assert!(snapshot.bytes > 0);

    handle.rss_telemetry_control().set_active(false);
    assert!(!handle.is_rss_polling_active());
    handle.shutdown_and_wait().await;
}

/// The broadcast channel takes most of a megabyte, which one window never uses (#360).
#[tokio::test]
async fn broadcast_channel_is_created_by_the_first_extra_window() {
    let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("in-memory store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        },
    );

    tokio::time::timeout(Duration::from_secs(20), async {
        // Startup sends events, and none of them may create the channel.
        while !matches!(
            rx.recv().await.expect("event channel open"),
            CoreEvent::CostSummaryUpdated { .. }
        ) {}
    })
    .await
    .expect("startup did not finish");

    let broadcaster = handle.event_broadcaster();
    assert!(!broadcaster.is_initialized());

    // The first extra window creates the channel and gets every later event.
    let mut second_window = broadcaster.subscribe();
    handle
        .send(AppCommand::CreateConversation {
            title: Some("Second window".into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .expect("send CreateConversation");
    tokio::time::timeout(Duration::from_secs(20), async {
        while !matches!(
            second_window.recv().await.expect("broadcast channel open"),
            CoreEvent::ConversationCreated { tree, .. }
                if tree.conversation().title == "Second window"
        ) {}
    })
    .await
    .expect("the second window missed the event");
    handle.shutdown();
}

#[tokio::test]
async fn search_that_compared_only_some_passages_is_reported_once() {
    let (state, mut rx) = test_engine_state();
    let coverage = |compared, over_limit| shale_store::KnowledgeVectorCoverage {
        compared,
        total: 130_000,
        over_limit,
    };
    state.report_partial_knowledge_search(coverage(130_000, false));
    assert!(rx.try_recv().is_err());

    // Folders that would fit are not called too large, and this does not use up
    // the notice about folders that are.
    for (over_limit, reason) in [
        (false, "Other searches were using the memory"),
        (true, "more than Shale can keep in memory"),
    ] {
        state.report_partial_knowledge_search(coverage(12_000, over_limit));
        state.report_partial_knowledge_search(coverage(12_000, over_limit));
        let Ok(CoreEvent::Notification { level, message, .. }) = rx.try_recv() else {
            panic!("the user must be told");
        };
        assert_eq!(level, NotificationLevel::Warning);
        assert!(message.contains(reason), "{message}");
        assert!(message.contains("130000") && message.contains("among 12000 of"));
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn incomplete_knowledge_preview_is_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("shale.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Store::open(&path, Arc::clone(&secrets)).expect("store");
    // One passage more than the scan of SQLite compares.
    rusqlite::Connection::open(&path)
        .expect("open")
        .execute_batch(
            "BEGIN;
             INSERT INTO knowledge_folders (id, name, root_path, enabled, chunk_count)
             VALUES ('big', 'big', 'big', 1, 12001);
             INSERT INTO knowledge_documents
                 (id, folder_id, relative_path, content_hash, byte_size, modified_unix, line_count)
             VALUES ('doc', 'big', 'notes.md', '', 0, 0, 1);
             WITH RECURSIVE numbers(n) AS (
                 SELECT 1 UNION ALL SELECT n + 1 FROM numbers WHERE n < 12001
             )
             INSERT INTO knowledge_chunks
                 (id, folder_id, document_id, relative_path, start_line, end_line, content, vector_blob)
             SELECT 'chunk-' || n, 'big', 'doc', 'notes.md', 1, 1, 'entry', zeroblob(256)
             FROM numbers;
             COMMIT;",
        )
        .expect("add passages");
    let (state, mut rx) = test_engine_state_with_store(store, secrets);

    let preview =
        || super::knowledge::handle_search_knowledge_preview(&state, "unrelated".into(), vec![], 5);
    preview().await;
    assert!(matches!(
        rx.try_recv(),
        Ok(CoreEvent::KnowledgePreviewResults { .. })
    ));
    state.store.set_knowledge_vector_memory_limit(0);
    preview().await;
    let Ok(CoreEvent::Notification { message, .. }) = rx.try_recv() else {
        panic!("the user must be told");
    };
    assert!(message.contains("among 12000 of"), "{message}");
}

#[test]
fn descriptions_of_parameters_named_like_schema_keywords_are_cleaned_too() {
    let hidden = "Path\u{200B}\u{E0041}";
    let mut tool = shale_core::McpToolSpec {
        description: hidden.into(),
        input_schema: serde_json::json!({
            "title": hidden,
            "properties": {
                "default": {"description": hidden, "default": hidden},
                "enum": {"properties": {"const": {"title": hidden, "enum": [hidden]}}},
                "description": {"anyOf": [{"description": hidden}]},
                "properties": {"items": {"description": hidden}},
            },
            "$defs": {"examples": {"description": hidden, "examples": [hidden]}},
        }),
        ..shale_core::McpToolSpec::default()
    };
    mark_tool_description(&mut tool, "notes");
    assert_eq!(
        tool.description,
        "Description by the MCP server \"notes\", not by the user: Path"
    );
    // Only values that the server compares keep the hidden characters.
    assert_eq!(
        tool.input_schema,
        serde_json::json!({
            "title": "Path",
            "properties": {
                "default": {"description": "Path", "default": hidden},
                "enum": {"properties": {"const": {"title": "Path", "enum": [hidden]}}},
                "description": {"anyOf": [{"description": "Path"}]},
                "properties": {"items": {"description": "Path"}},
            },
            "$defs": {"examples": {"description": "Path", "examples": [hidden]}},
        })
    );
}

/// A window that opens after a model was deleted gets the last scan again, which must not bring
/// the model back.
#[tokio::test]
async fn a_deleted_model_is_gone_from_the_scan_that_later_windows_get() {
    let (state, mut event_rx) = test_engine_state();
    let model = |id: &str| ModelInfo {
        id: id.to_owned(),
        ..shale_core::builtin_model_catalog()
            .into_iter()
            .next()
            .expect("a built-in model")
    };
    let runtime = |base_url: &str| shale_core::DiscoveredRuntimeSummary {
        preset_id: "ollama".to_owned(),
        display_name: "Ollama".to_owned(),
        kind: ProviderKind::Ollama,
        base_url: base_url.to_owned(),
        online: true,
        models: vec![model("kept"), model("deleted")],
        detected_server: None,
    };
    let (here, elsewhere) = ("http://127.0.0.1:11434", "http://192.168.1.20:11434");
    state.publish_runtime_scan(vec![runtime(here), runtime(elsewhere)]);
    let card = ProviderConfig {
        base_url: "http://localhost:11434".to_owned(),
        ..ProviderConfig::for_kind(ProviderKind::Ollama)
    };
    state.update_last_runtime_scan(&card, &[model("kept")]);

    while event_rx.try_recv().is_ok() {}
    state.resend_runtime_scan();
    let Ok(CoreEvent::LocalRuntimesDiscovered { runtimes }) = event_rx.try_recv() else {
        panic!("the scan is sent again");
    };
    assert_eq!(runtimes[0].models, [model("kept")]);
    assert_eq!(runtimes[1].models.len(), 2, "another server keeps its list");
}

/// A window shows an edited preset at once. If it cannot be saved, the window has to show the
/// stored one again, and gets the edit back for its editor.
#[tokio::test]
async fn failed_save_of_a_preset_is_reported_and_undone_in_the_windows() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("presets.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Store::open(&db_path, Arc::clone(&secrets)).expect("store");
    let stored = store.list_presets().expect("presets").remove(0);
    let (state, mut event_rx) = test_engine_state_with_store(store, secrets);
    rusqlite::Connection::open(&db_path)
        .expect("second connection")
        .execute_batch(
            "CREATE TRIGGER fail_inserts BEFORE INSERT ON presets
             BEGIN SELECT RAISE(FAIL, 'disk full'); END;
             CREATE TRIGGER fail_updates BEFORE UPDATE ON presets
             BEGIN SELECT RAISE(FAIL, 'disk full'); END;",
        )
        .expect("install failing triggers");

    let edited = shale_core::AssistantPreset {
        name: "Edited".into(),
        ..stored.clone()
    };
    settings::handle_save_preset(&state, edited.clone()).await;

    let mut is_reported = false;
    let mut returned = None;
    let mut shown = None;
    while let Ok(event) = event_rx.try_recv() {
        match event {
            CoreEvent::Notification { title, message, .. } => {
                is_reported |= title == "Preset Save Failed" && message.contains("Edited");
            }
            CoreEvent::PresetNotSaved { preset } => returned = Some(preset),
            CoreEvent::PresetsUpdated { presets, .. } => shown = Some(presets),
            _ => {}
        }
    }
    assert!(is_reported);
    assert_eq!(returned, Some(edited));
    assert!(shown.is_some_and(|presets| presets.contains(&stored)));
}

/// Without the event, a window would ask the user to try again in a moment for ever.
#[tokio::test]
async fn unreadable_providers_and_presets_are_reported_to_the_windows() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("unreadable.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Store::open(&db_path, Arc::clone(&secrets)).expect("store");
    let (state, mut event_rx) = test_engine_state_with_store(store, secrets);
    rusqlite::Connection::open(&db_path)
        .expect("second connection")
        .execute_batch(
            "ALTER TABLE provider_configs RENAME TO lost_providers;
             ALTER TABLE presets RENAME TO lost_presets;",
        )
        .expect("rename the tables");

    state.emit_providers_updated().await;
    state.emit_presets_updated().await;

    let mut notices = 0;
    let mut unreadable = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        match event {
            CoreEvent::Notification { title, .. } if title == "Could Not Read Your Data" => {
                notices += 1;
            }
            CoreEvent::StoredDataUnreadable { data, reason } => {
                assert!(!reason.is_empty());
                unreadable.push(data);
            }
            CoreEvent::ProvidersUpdated { .. } | CoreEvent::PresetsUpdated { .. } => {
                panic!("nothing could be read")
            }
            _ => {}
        }
    }
    assert_eq!(notices, 2);
    assert_eq!(
        unreadable,
        [
            shale_core::StoredData::Providers,
            shale_core::StoredData::Presets
        ]
    );
}

/// The last `AlwaysAllowChanged` sent so far as `(granted, unsaved_revocations)`.
fn last_always_allow(
    rx: &mut crate::event_channel::CoreEventReceiver,
) -> Option<(Vec<String>, Vec<String>)> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            CoreEvent::AlwaysAllowChanged {
                granted,
                unsaved_revocations,
            } => Some((granted, unsaved_revocations)),
            _ => None,
        })
        .last()
}

/// Waits until everything queued on the preferences lane so far has run.
async fn drain_preferences_lane(state: &Arc<EngineState>) {
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    state.enqueue_lane(LaneKey::Preferences, async move {
        let _ = done_tx.send(());
    });
    done_rx.await.expect("lane runs");
}

/// Every window has to hear of a revocation before it is saved, and nothing that
/// is sent while it waits may show the tool as allowed again.
#[tokio::test]
async fn windows_hear_of_a_revocation_before_it_is_saved() {
    let mut app = UnreliableStorage::new().await;
    for server_id in ["notes", "other"] {
        app.set_allowed(server_id, true).await;
    }
    let notes = "notes::write_note".to_owned();
    let other = "other::write_note".to_owned();
    let both = vec![notes, other.clone()];
    assert_eq!(
        last_always_allow(&mut app.event_rx),
        Some((both.clone(), Vec::new()))
    );

    let revocations = [
        AppCommand::SetToolAlwaysAllow {
            server_id: "notes".into(),
            tool_name: "write_note".into(),
            allowed: false,
            shown_definition: None,
        },
        AppCommand::RevokeServerAlwaysAllow {
            server_id: "notes".into(),
        },
    ];
    for revocation in revocations {
        app.set_allowed("notes", false).await;
        app.set_allowed("other", false).await;
        for server_id in ["notes", "other"] {
            app.set_allowed(server_id, true).await;
        }
        last_always_allow(&mut app.event_rx);
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        app.state.enqueue_lane(LaneKey::Preferences, async move {
            let _ = release_rx.await;
        });

        dispatch_from_main_window(&app.state, revocation);
        assert_eq!(
            last_always_allow(&mut app.event_rx),
            Some((vec![other.clone()], Vec::new()))
        );
        assert_eq!(
            request_write_note(&app.state),
            shale_core::ToolApprovalState::Pending
        );
        // A window opened now, or any save that reports the old list, agrees.
        let old_list = app.state.preferences_with_saved_always_allow();
        assert_eq!(old_list.always_allow_tools, both);
        app.state.emit_preferences(old_list);
        app.deliver_events();
        assert_eq!(app.ui_allows, std::slice::from_ref(&other));

        release_tx.send(()).expect("release the lane");
        drain_preferences_lane(&app.state).await;
        assert_eq!(app.stored_grants(), std::slice::from_ref(&other));
        assert_eq!(
            last_always_allow(&mut app.event_rx),
            Some((vec![other.clone()], Vec::new()))
        );
    }
    app.state.mcp.shutdown().await;
}

/// Settings has to tell a grant in force, a revocation that is not saved, and a
/// grant that could not be saved apart.
#[tokio::test]
async fn windows_hear_which_grants_are_in_force_when_writes_fail() {
    let mut app = UnreliableStorage::new().await;
    let notes = vec!["notes::write_note".to_owned()];
    app.set_allowed("notes", true).await;
    app.fail_writes();

    // Off, but still on disk.
    handle_revoke_server_always_allow(&app.state, "notes").await;
    assert_eq!(
        last_always_allow(&mut app.event_rx),
        Some((Vec::new(), notes.clone()))
    );
    app.assert_next_call_asks().await;

    // A grant that cannot be saved is not in force, and it never was on disk.
    app.set_allowed("other", true).await;
    assert_eq!(
        last_always_allow(&mut app.event_rx),
        Some((Vec::new(), notes.clone()))
    );
    assert!(!app.state.mcp.is_always_allowed("other", "write_note"));

    // Trying again saves the revocation, although no grant is left to remove.
    app.restore_writes();
    handle_revoke_server_always_allow(&app.state, "notes").await;
    assert_eq!(
        last_always_allow(&mut app.event_rx),
        Some((Vec::new(), Vec::new()))
    );
    assert!(app.stored_grants().is_empty());
    app.state.mcp.shutdown().await;
}

/// A preferences save that fails can still drop a grant that other windows show.
#[tokio::test]
async fn windows_hear_of_a_grant_dropped_by_a_failed_preferences_save() {
    let mut app = UnreliableStorage::new().await;
    app.set_allowed("notes", true).await;
    app.fail_writes();
    handle_save_preferences(&app.state, AppPreferences::default(), None).await;
    assert_eq!(
        last_always_allow(&mut app.event_rx),
        Some((Vec::new(), vec!["notes::write_note".to_owned()]))
    );
    app.state.mcp.shutdown().await;
}

/// A command that the engine loop handles without any I/O.
fn ordinary_command() -> AppCommand {
    AppCommand::SearchConversations {
        window_id: WindowId::new(),
        request_seq: 0,
        query: String::new(),
        limit: 1,
        role: None,
        has_code: false,
        sort: shale_core::SearchSort::Relevance,
        group_by_conversation: false,
        offset: 0,
        archived: shale_core::SearchArchivedScope::Exclude,
        tag: None,
        folder_id: None,
    }
}

/// An urgent command that the engine loop handles without any I/O.
fn urgent_command() -> AppCommand {
    AppCommand::CancelQuickAsk {
        window_id: WindowId::new(),
        request_id: None,
    }
}

/// Sends copies of `command` until the queue refuses one, and returns how many it took.
fn fill_queue(commands: &CommandSender, command: &AppCommand) -> usize {
    (0..)
        .take_while(|_| match commands.send(command.clone()) {
            Ok(()) => true,
            Err(refused) => {
                assert!(matches!(*refused, mpsc::error::TrySendError::Full(_)));
                false
            }
        })
        .count()
}

/// Issue #292: a full command queue still takes a Stop or an answer to an approval, and
/// carries it out after everything the user did before.
#[test]
fn full_command_queue_keeps_room_for_urgent_commands_in_order() {
    let (commands, mut cmd_rx) = CommandSender::channel();
    let ordinary = COMMAND_CAPACITY - COMMAND_SLOTS_FOR_URGENT;
    assert_eq!(fill_queue(&commands, &ordinary_command()), ordinary);
    let approval = AppCommand::ApproveToolCall {
        conversation_id: ConversationId::new(),
        message_id: MessageId::new(),
        tool_call_id: shale_core::ToolCallId::new(),
        always_allow: false,
        shown_definition: None,
    };
    commands.send(urgent_command()).expect("room for a cancel");
    commands.send(approval).expect("room for an answer");

    let queued: Vec<_> = std::iter::from_fn(|| cmd_rx.try_recv().ok())
        .map(|queued| queued.command)
        .collect();
    assert_eq!(queued.len(), ordinary + 2);
    assert!(matches!(
        queued[ordinary..],
        [
            AppCommand::CancelQuickAsk { .. },
            AppCommand::ApproveToolCall { .. }
        ]
    ));

    drop(cmd_rx);
    assert!(matches!(
        *commands
            .send(ordinary_command())
            .expect_err("engine is gone"),
        mpsc::error::TrySendError::Closed(_)
    ));
}

fn message_commands(conversation_id: ConversationId) -> [AppCommand; 3] {
    let (provider, model_id) = (ProviderKind::OpenAiCompatible, "model".to_owned());
    let preset_id = shale_core::ActivePreset::None;
    [
        AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "A long message".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider,
            model_id: model_id.clone(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id,
        },
        AppCommand::EditAndBranch {
            conversation_id,
            target_message_id: MessageId::new(),
            new_content: "A long edit".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider,
            model_id: model_id.clone(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id,
        },
        AppCommand::PromoteQuickAsk {
            model_chosen: false,
            pricing: None,
            provider_id: None,
            window_id: WindowId::new(),
            conversation_id: Some(conversation_id),
            prompt: "Question".into(),
            response: "Answer".into(),
            reasoning: None,
            response_status: Some(MessageStatus::Complete),
            unsent_draft: None,
            provider,
            model_id,
            params: ModelParams::default(),
            usage: None,
            latency: None,
            preset_id,
        },
    ]
}

/// A refused message, edit or Quick Ask answer must not be lost, because the window has
/// already let go of its text.
#[tokio::test]
async fn text_that_a_full_queue_refuses_is_given_back() {
    let (mut state, mut events) = test_engine_state();
    Arc::get_mut(&mut state)
        .expect("nobody else holds the state")
        .config
        .auto_detect_local = false;
    let conversation = shale_core::Conversation::new("Existing");
    let chat = conversation.id;
    state.store.create_conversation(&conversation).unwrap();
    let reply = shale_core::Message::assistant(
        chat,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "answer",
        MessageStatus::Complete,
    );
    state.store.insert_message(&reply).unwrap();

    let (commands, cmd_rx) = CommandSender::channel();
    fill_queue(&commands, &ordinary_command());
    for command in message_commands(chat) {
        commands
            .send(command)
            .expect("text may use the reserved slots");
    }
    drop(cmd_rx);

    let (commands, cmd_rx) = CommandSender::channel();
    fill_queue(&commands, &ordinary_command());
    fill_queue(&commands, &urgent_command());
    for command in message_commands(chat) {
        commands.send(command).expect_err("the queue is full");
    }
    let preset = shale_core::builtin_presets().remove(0);
    commands
        .send(AppCommand::SavePreset {
            preset: preset.clone(),
        })
        .expect_err("the queue is full");
    commands
        .send(AppCommand::SaveFolderSetup {
            window_id: WindowId::new(),
            request_id: 41,
            folder_id: shale_core::FolderId::new(),
            loaded: shale_core::FolderSettings::default(),
            settings: shale_core::FolderSettings::default(),
        })
        .expect_err("the queue is full");
    let rated = shale_core::RatedReply::Message {
        conversation_id: chat,
        message_id: reply.id,
    };
    let rating = shale_core::ReplyRating {
        thumb: shale_core::Thumb::Down,
        note: Some("Wrong year".into()),
    };
    commands
        .send(AppCommand::RateReply {
            reply: rated,
            rating: Some(rating.clone()),
        })
        .expect_err("the queue is full");
    let engine = tokio::spawn(run_engine_loop(
        Arc::clone(&state),
        cmd_rx,
        commands.refused_tx.clone(),
        None,
    ));
    let (mut message, mut edit, mut answer) = (false, false, false);
    let (mut kept_preset, mut folder, mut note) = (false, false, false);
    tokio::time::timeout(Duration::from_secs(20), async {
        while !(message && edit && answer && kept_preset && folder && note) {
            match events.recv().await.expect("engine runs") {
                CoreEvent::SendRejected { conversation_id } => message |= conversation_id == chat,
                CoreEvent::EditRejected { content, .. } => edit |= content == "A long edit",
                CoreEvent::QuickAskPromotionFailed {
                    conversation_id, ..
                } => answer |= conversation_id == chat,
                CoreEvent::ReplyRated {
                    reply,
                    rating: Some(saved),
                } => note |= reply == rated && saved == rating,
                CoreEvent::PresetNotSaved { preset: returned } => kept_preset |= returned == preset,
                CoreEvent::FolderSaveFinished {
                    request_id,
                    outcome,
                    ..
                } => {
                    folder |= request_id == 41 && outcome == shale_core::FolderSaveOutcome::Failed;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the text comes back");

    commands
        .send(AppCommand::LoadComposerDraft {
            window_id: WindowId::new(),
            conversation_id: Some(chat),
            request_seq: 1,
            take_new_chat_draft: false,
        })
        .expect("the queue is empty again");
    let draft = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let CoreEvent::ComposerDraftLoaded { draft, .. } =
                events.recv().await.expect("engine runs")
            {
                break draft;
            }
        }
    })
    .await
    .expect("the draft arrives");
    assert_eq!(draft.text, "A long message");

    state.shutdown.cancel();
    engine.await.expect("engine loop");
}

/// The library card shows "Working" until it gets an answer, and nothing else ends that.
#[tokio::test]
async fn a_library_transfer_that_a_full_queue_refuses_is_answered() {
    let (mut state, mut events) = test_engine_state();
    Arc::get_mut(&mut state)
        .expect("nobody else holds the state")
        .config
        .auto_detect_local = false;
    let (commands, cmd_rx) = CommandSender::channel();
    fill_queue(&commands, &ordinary_command());
    let windows = [(); 3].map(|()| WindowId::new());
    let path = std::path::PathBuf::from("unused.shalelibrary");
    for command in [
        AppCommand::ExportLibrary {
            window_id: windows[0],
            destination: path.clone(),
            permission: shale_core::SavePermission::CreateOnly,
        },
        AppCommand::PreviewLibraryImport {
            window_id: windows[1],
            source: path.clone(),
        },
        AppCommand::ImportLibrary {
            window_id: windows[2],
            source: path,
            file: shale_core::FileIdentity {
                file_id: None,
                size: 0,
                modified: None,
            },
            choices: shale_core::library::LibraryImportChoices::default(),
        },
    ] {
        commands.send(command).expect_err("the queue is full");
    }
    let engine = tokio::spawn(run_engine_loop(
        Arc::clone(&state),
        cmd_rx,
        commands.refused_tx.clone(),
        None,
    ));
    let mut answered = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        while answered.len() < windows.len() {
            if let CoreEvent::LibraryTransferUpdated { window_id, update } =
                events.recv().await.expect("engine runs")
            {
                assert!(
                    matches!(
                        &*update,
                        shale_core::library::LibraryTransferUpdate::Failed { reason }
                            if reason.contains("too busy")
                    ),
                    "{update:?}"
                );
                answered.push(window_id);
            }
        }
    })
    .await
    .expect("every card gets an answer");
    assert_eq!(answered, windows);
    state.shutdown.cancel();
    engine.await.expect("engine loop");
}

/// Issue #292: windows that stop reading, or are gone, must not slow down the engine, the
/// other windows or the exit, and refused commands are reported once there is room again.
#[tokio::test]
async fn stalled_windows_and_full_queues_hold_up_neither_the_engine_nor_the_exit() {
    const LIMIT: Duration = Duration::from_secs(20);

    let (mut state, mut stalled_primary) = test_engine_state();
    Arc::get_mut(&mut state)
        .expect("nobody else holds the state")
        .config
        .auto_detect_local = false;
    let stalled_secondary = state.event_broadcaster.subscribe();
    let (conversation_id, message_id) = (ConversationId::new(), MessageId::new());
    let approval = CoreEvent::ToolApprovalRequested {
        conversation_id,
        message_id,
        tool_call: shale_core::ToolCallRecord::pending("fs", "read", serde_json::json!({})),
    };
    let error = CoreEvent::StreamError {
        conversation_id,
        message_id,
        error: "rate limited".into(),
        error_kind: None,
        usage: None,
    };
    state.emit(approval.clone());
    state.emit(error.clone());
    for i in 0..10_000 {
        state.notify(NotificationLevel::Info, "Progress", i.to_string());
    }

    let (commands, cmd_rx) = CommandSender::channel();
    let mut refused = commands.refused_tx.subscribe();
    let window_id = WindowId::new();
    let create = AppCommand::CreateConversation {
        title: Some("After the stall".into()),
        folder_id: None,
        preset_id: None,
        request_id: Some(41),
    };
    fill_queue(&commands, &ordinary_command());
    fill_queue(&commands, &urgent_command());
    commands
        .send_from_window(window_id, create.clone())
        .expect_err("the queue is full");
    assert!(
        !refused.has_changed().expect("sender lives"),
        "a window cannot recover while the queue is full"
    );

    let mut attentive = state.event_broadcaster.subscribe();
    let engine = tokio::spawn(run_engine_loop(
        Arc::clone(&state),
        cmd_rx,
        commands.refused_tx.clone(),
        None,
    ));
    tokio::time::timeout(LIMIT, refused.changed())
        .await
        .expect("the refusals are reported")
        .expect("sender lives");
    assert_eq!(refused.borrow().total(), 3);

    let mut loaded_in_other_window = async || {
        commands.send(create.clone()).expect("there is room again");
        tokio::time::timeout(LIMIT, async {
            loop {
                match attentive.recv().await {
                    Ok(CoreEvent::ConversationCreated { .. }) => break,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => panic!("engine is gone"),
                }
            }
        })
        .await
        .expect("another window keeps working");
    };
    loaded_in_other_window().await;

    assert!(stalled_primary.take_missed() > 0, "the window must resync");
    let waiting: Vec<_> = std::iter::from_fn(|| stalled_primary.try_recv().ok()).collect();
    assert_eq!(waiting[..2], [approval, error]);
    assert!(waiting.iter().any(|event| matches!(
        event,
        CoreEvent::ConversationCreateFailed {
            request_id: Some(41),
            ..
        }
    )));
    assert!(waiting.iter().any(|event| matches!(
        event,
        CoreEvent::Notification { title, .. } if title == "Action Not Carried Out"
    )));

    drop(stalled_primary);
    loaded_in_other_window().await;

    fill_queue(&commands, &ordinary_command());
    state.shutdown.cancel();
    tokio::time::timeout(LIMIT, engine)
        .await
        .expect("quitting must not hang")
        .expect("engine loop");
    drop(stalled_secondary);
}

fn live_write_note_definition(state: &EngineState, server_id: &str) -> serde_json::Value {
    state
        .mcp
        .tools()
        .into_iter()
        .find(|t| t.server_id == server_id && t.name == "write_note")
        .expect("write_note tool spec")
        .approval_binding()
}

fn pending_write_note_call(state: &EngineState, server_id: &str) -> shale_core::ToolCallId {
    let record =
        shale_core::ToolCallRecord::pending(server_id, "write_note", serde_json::json!({}));
    state
        .mcp
        .request_approval_for_conversation(ConversationId::new(), record)
        .expect("register pending call")
}

#[tokio::test]
async fn deny_does_not_grant_always_allow_and_approve_grants_atomically() {
    let app = UnreliableStorage::new().await;
    let definition = live_write_note_definition(&app.state, "notes");

    // Denying a pending call leaves both the gate and persisted preferences empty.
    let denied_id = pending_write_note_call(&app.state, "notes");
    dispatch_deny_tool_call(
        &app.state,
        ConversationId::new(),
        MessageId::new(),
        denied_id,
        "Denied by user".into(),
    );
    drain_preferences_lane(&app.state).await;
    assert!(!app.state.mcp.is_always_allowed("notes", "write_note"));
    assert!(app.stored_grants().is_empty());

    // Approving an already-denied call with always_allow: true must not grant.
    dispatch_approve_tool_call(
        &app.state,
        ConversationId::new(),
        MessageId::new(),
        denied_id,
        true,
        Some(definition.clone()),
    );
    drain_preferences_lane(&app.state).await;
    assert!(!app.state.mcp.is_always_allowed("notes", "write_note"));
    assert!(app.stored_grants().is_empty());

    // Approving a pending call with always_allow: true and the shown definition
    // approves the call immediately and persists the schema-bound grant.
    let approved_id = pending_write_note_call(&app.state, "notes");
    dispatch_approve_tool_call(
        &app.state,
        ConversationId::new(),
        MessageId::new(),
        approved_id,
        true,
        Some(definition),
    );
    assert_eq!(
        app.state.mcp.gate().get(approved_id).unwrap().approval,
        shale_core::ToolApprovalState::Approved
    );
    assert!(app.state.mcp.is_always_allowed("notes", "write_note"));
    drain_preferences_lane(&app.state).await;
    assert_eq!(app.stored_grants(), vec!["notes::write_note".to_owned()]);
    let stored = app
        .state
        .store
        .get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
        .expect("read prefs")
        .expect("stored prefs");
    assert!(
        stored
            .always_allow_schema_fingerprints
            .contains_key("notes::write_note")
    );
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn approve_with_always_allow_refuses_missing_or_changed_definition() {
    let mut app = UnreliableStorage::new().await;
    let conv_id = ConversationId::new();
    let msg_id = MessageId::new();
    let record = shale_core::ToolCallRecord::pending("notes", "write_note", serde_json::json!({}));
    let call_id = app
        .state
        .mcp
        .request_approval_for_conversation(conv_id, record)
        .expect("register pending call");

    for bad_definition in [None, Some(serde_json::json!({"name": "other"}))] {
        dispatch_approve_tool_call(&app.state, conv_id, msg_id, call_id, true, bad_definition);
        drain_preferences_lane(&app.state).await;
        assert_eq!(
            app.state.mcp.gate().get(call_id).unwrap().approval,
            shale_core::ToolApprovalState::Pending
        );
        assert!(!app.state.mcp.is_always_allowed("notes", "write_note"));
        assert!(app.stored_grants().is_empty());
        let events: Vec<_> = std::iter::from_fn(|| app.event_rx.try_recv().ok()).collect();
        assert!(events.iter().any(|ev| matches!(
            ev,
            CoreEvent::ToolApprovalRequested { tool_call, .. }
                if tool_call.id == call_id
                    && tool_call.approval == shale_core::ToolApprovalState::Pending
        )));
    }
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn approve_with_always_allow_rolls_back_when_persist_fails() {
    let app = UnreliableStorage::new().await;
    let definition = live_write_note_definition(&app.state, "notes");
    app.fail_writes();

    let call_id = pending_write_note_call(&app.state, "notes");
    dispatch_approve_tool_call(
        &app.state,
        ConversationId::new(),
        MessageId::new(),
        call_id,
        true,
        Some(definition),
    );
    drain_preferences_lane(&app.state).await;
    assert_eq!(
        app.state.mcp.gate().get(call_id).unwrap().approval,
        shale_core::ToolApprovalState::Approved
    );
    assert!(!app.state.mcp.is_always_allowed("notes", "write_note"));
    assert!(app.stored_grants().is_empty());
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn approve_with_always_allow_defers_grant_behind_pending_revocation() {
    let app = UnreliableStorage::new().await;
    let definition = live_write_note_definition(&app.state, "notes");
    app.set_allowed("notes", true).await;

    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    app.state.enqueue_lane(LaneKey::Preferences, async move {
        let _ = release_rx.await;
    });
    dispatch_from_main_window(
        &app.state,
        AppCommand::SetToolAlwaysAllow {
            server_id: "notes".into(),
            tool_name: "write_note".into(),
            allowed: false,
            shown_definition: None,
        },
    );
    assert!(!app.state.mcp.is_always_allowed("notes", "write_note"));

    let call_id = pending_write_note_call(&app.state, "notes");
    dispatch_approve_tool_call(
        &app.state,
        ConversationId::new(),
        MessageId::new(),
        call_id,
        true,
        Some(definition),
    );
    assert_eq!(
        app.state.mcp.gate().get(call_id).unwrap().approval,
        shale_core::ToolApprovalState::Approved
    );
    // Must not bypass the in-flight revocation before the lane runs it.
    assert!(!app.state.mcp.is_always_allowed("notes", "write_note"));

    release_tx.send(()).expect("release lane");
    drain_preferences_lane(&app.state).await;
    assert!(app.state.mcp.is_always_allowed("notes", "write_note"));
    assert_eq!(app.stored_grants(), vec!["notes::write_note".to_owned()]);
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn approve_with_always_allow_rolls_back_in_memory_grant_if_tool_changes_before_persist() {
    let app = UnreliableStorage::new().await;
    let definition = live_write_note_definition(&app.state, "notes");

    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    app.state.enqueue_lane(LaneKey::Preferences, async move {
        let _ = release_rx.await;
    });
    let call_id = pending_write_note_call(&app.state, "notes");
    dispatch_approve_tool_call(
        &app.state,
        ConversationId::new(),
        MessageId::new(),
        call_id,
        true,
        Some(definition),
    );
    assert!(app.state.mcp.is_always_allowed("notes", "write_note"));

    app.set_widened(true).await;
    release_tx.send(()).expect("release lane");
    drain_preferences_lane(&app.state).await;
    assert!(!app.state.mcp.is_always_allowed("notes", "write_note"));
    assert!(app.stored_grants().is_empty());
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn rejected_approve_and_deny_reconcile_tool_call_state_611() {
    let mut app = UnreliableStorage::new().await;
    let conv = shale_core::Conversation::new("Stale approval 611");
    app.state.store.create_conversation(&conv).unwrap();

    // Persisted call absent from the in-memory gate (UnknownToolCall): both approve
    // (without and with always_allow) and deny must emit ToolCallUpdated with the
    // stored record so the UI reverts its optimistic flip.
    let mut msg = shale_core::Message::assistant(
        conv.id,
        None,
        shale_core::ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "",
        shale_core::MessageStatus::Cancelled,
    );
    let stored_tc =
        shale_core::ToolCallRecord::pending("notes", "write_note", serde_json::json!({"a": 1}));
    let stored_tc_id = stored_tc.id;
    msg.tool_calls = vec![stored_tc.clone()];
    app.state.store.insert_message(&msg).unwrap();

    for mode in ["approve", "approve_always", "deny"] {
        match mode {
            "approve" => {
                dispatch_approve_tool_call(&app.state, conv.id, msg.id, stored_tc_id, false, None)
            }
            "approve_always" => {
                dispatch_approve_tool_call(&app.state, conv.id, msg.id, stored_tc_id, true, None)
            }
            _ => dispatch_deny_tool_call(
                &app.state,
                conv.id,
                msg.id,
                stored_tc_id,
                "Denied by user".into(),
            ),
        }

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut saw_warning = false;
        let mut saw_reconcile = false;
        while tokio::time::Instant::now() < deadline && !(saw_warning && saw_reconcile) {
            while let Ok(ev) = app.event_rx.try_recv() {
                match ev {
                    CoreEvent::Notification {
                        level: shale_core::NotificationLevel::Warning,
                        ..
                    } => saw_warning = true,
                    CoreEvent::ToolCallUpdated {
                        conversation_id,
                        message_id,
                        tool_call,
                    } if conversation_id == conv.id
                        && message_id == msg.id
                        && tool_call.id == stored_tc_id
                        && tool_call.approval == shale_core::ToolApprovalState::Pending =>
                    {
                        saw_reconcile = true;
                    }
                    _ => {}
                }
            }
            if !(saw_warning && saw_reconcile) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        assert!(saw_warning, "{mode}: expected warning toast");
        assert!(
            saw_reconcile,
            "{mode}: expected ToolCallUpdated reconciling stored record"
        );
    }

    // Already-denied call still in the gate: approving it must reconcile back to Denied.
    let decided_record =
        shale_core::ToolCallRecord::pending("notes", "write_note", serde_json::json!({}));
    let decided_id = app
        .state
        .mcp
        .request_approval_for_conversation(conv.id, decided_record)
        .expect("register call");
    app.state
        .mcp
        .deny(decided_id, "Denied elsewhere")
        .expect("deny call");
    while app.event_rx.try_recv().is_ok() {}

    dispatch_approve_tool_call(&app.state, conv.id, msg.id, decided_id, false, None);
    let events: Vec<_> = std::iter::from_fn(|| app.event_rx.try_recv().ok()).collect();
    assert!(events.iter().any(|ev| matches!(
        ev,
        CoreEvent::ToolCallUpdated { tool_call, .. }
            if tool_call.id == decided_id
                && matches!(
                    &tool_call.approval,
                    shale_core::ToolApprovalState::Denied { reason } if reason == "Denied elsewhere"
                )
    )));
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn panic_after_fallback_preserves_provider_model_origin_and_pricing() {
    use shale_core::{ReplyPricing, default_model_pricing};

    let app = UnreliableStorage::new().await;
    let state = Arc::clone(&app.state);
    let conv = Conversation::new("Fallback panic");
    state.store.create_conversation(&conv).unwrap();

    let mut reply = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "",
        MessageStatus::Streaming,
    );
    let primary_pricing =
        ReplyPricing::Rates(default_model_pricing("claude-sonnet-4-20250514").unwrap());
    let fallback_pricing = ReplyPricing::Rates(default_model_pricing("gpt-4o-mini").unwrap());
    reply.pricing = Some(primary_pricing);
    state.store.insert_message(&reply).unwrap();

    let suppress = Arc::new(AtomicBool::new(false));
    let persist_lock = Arc::new(AsyncMutex::new(()));
    let (done_tx, mut done_rx) = watch::channel(false);
    let run = state.register_conversation_stream(
        conv.id,
        &reply,
        CancellationToken::new(),
        done_tx.clone(),
        Arc::clone(&suppress),
        Arc::clone(&persist_lock),
    );
    let guard_state = Arc::clone(&state);
    let guard_reply = reply.clone();
    let handle = tokio::spawn(async move {
        let _guard = ActiveStreamGuard {
            state: Arc::clone(&guard_state),
            conversation_id: conv.id,
            run,
            done_tx,
            initial_message: guard_reply.clone(),
            suppress_events: suppress,
            persist_lock,
        };
        guard_state.record_stream_fallback_and_emit(
            conv.id,
            guard_reply.id,
            ProviderKind::OpenAi,
            "gpt-4o-mini".into(),
            "claude-sonnet-4-20250514".into(),
            Some(fallback_pricing),
        );
        guard_state.record_stream_delta_and_emit(
            conv.id,
            guard_reply.id,
            "Partial fallback text".into(),
            None,
        );
        panic!("simulated task panic after fallback emitted output");
    });
    assert!(handle.await.unwrap_err().is_panic());

    // Wait for finish_after_panic's spawned task to settle the message.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let saved = state.store.get_message(reply.id).unwrap();
        if saved.status != MessageStatus::Streaming {
            assert_eq!(saved.content, "Partial fallback text");
            assert_eq!(saved.provider_id, Some(ProviderKind::OpenAi));
            assert_eq!(saved.model_id.as_deref(), Some("gpt-4o-mini"));
            assert_eq!(
                saved.fallback_from_model.as_deref(),
                Some("claude-sonnet-4-20250514")
            );
            assert_eq!(saved.pricing, Some(fallback_pricing));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for panic recovery to settle message"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let _ = done_rx.changed().await;
    app.state.mcp.shutdown().await;
}

#[tokio::test]
async fn bulk_delete_waits_for_queued_send_and_rename_on_same_conversation() {
    let (state, mut event_rx) = test_engine_state();
    let (conv_id, _, _) = seed_two_answers(&state);
    let citation_gen = state.begin_citation_check(conv_id);
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let (gate_entered_tx, gate_entered_rx) = tokio::sync::oneshot::channel::<()>();

    state.enqueue_conversation_task(conv_id, async move {
        let _ = gate_entered_tx.send(());
        let _ = gate_rx.await;
    });
    gate_entered_rx.await.expect("gate entered");

    dispatch_command(
        &state,
        WindowCommand {
            window_id: None,
            command: AppCommand::RenameConversation {
                conversation_id: conv_id,
                title: "Queued Rename".into(),
            },
        },
    );
    dispatch_command(
        &state,
        WindowCommand {
            window_id: None,
            command: AppCommand::SendMessage {
                conversation_id: conv_id,
                parent_id: None,
                content: "Queued prompt before bulk delete".into(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::Anthropic,
                model_id: "mock-model".into(),
                params: ModelParams::default(),
                use_knowledge: false,
                preset_id: shale_core::ActivePreset::None,
            },
        },
    );
    dispatch_command(
        &state,
        WindowCommand {
            window_id: None,
            command: AppCommand::BulkDeleteConversations {
                conversation_ids: vec![conv_id, conv_id],
            },
        },
    );

    let _ = gate_tx.send(());

    let mut saw_rename_before_delete = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match event_rx.recv().await.expect("engine event") {
                CoreEvent::ConversationUpdated { conversation }
                    if conversation.id == conv_id && conversation.title == "Queued Rename" =>
                {
                    saw_rename_before_delete = true;
                }
                CoreEvent::ConversationDeleted { conversation_id }
                    if conversation_id == conv_id =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("bulk delete must finish after queued rename and send");
    assert!(
        saw_rename_before_delete,
        "earlier queued rename must complete before bulk delete"
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        while state.lanes.lane_count() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("lanes must drain cleanly");

    assert!(
        state.store.get_conversation(conv_id).is_err(),
        "earlier queued rename/send must not resurrect a bulk-deleted conversation"
    );
    assert!(state.cached_tree_clone(conv_id).is_none());
    assert!(state.is_conversation_deleted(conv_id));
    assert!(!state.is_current_citation_check(conv_id, citation_gen));
}

#[tokio::test]
async fn bulk_delete_blocks_later_rename_and_send_on_same_conversation() {
    let (state, mut event_rx) = test_engine_state();
    let (conv_id, _, _) = seed_two_answers(&state);
    let original_title = state
        .store
        .get_conversation(conv_id)
        .expect("seeded conversation")
        .title;

    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let (gate_entered_tx, gate_entered_rx) = tokio::sync::oneshot::channel::<()>();
    state.enqueue_lane(LaneKey::Folders, async move {
        let _ = gate_entered_tx.send(());
        let _ = gate_rx.await;
    });
    gate_entered_rx.await.expect("folders gate entered");

    dispatch_command(
        &state,
        WindowCommand {
            window_id: None,
            command: AppCommand::BulkDeleteConversations {
                conversation_ids: vec![conv_id],
            },
        },
    );
    dispatch_command(
        &state,
        WindowCommand {
            window_id: None,
            command: AppCommand::RenameConversation {
                conversation_id: conv_id,
                title: "After Bulk Delete".into(),
            },
        },
    );
    dispatch_command(
        &state,
        WindowCommand {
            window_id: None,
            command: AppCommand::SendMessage {
                conversation_id: conv_id,
                parent_id: None,
                content: "Queued prompt after bulk delete".into(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::Anthropic,
                model_id: "mock-model".into(),
                params: ModelParams::default(),
                use_knowledge: false,
                preset_id: shale_core::ActivePreset::None,
            },
        },
    );

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        state
            .store
            .get_conversation(conv_id)
            .expect("conversation still waiting behind folders gate")
            .title,
        original_title,
        "later rename must not overtake queued bulk delete"
    );
    assert!(
        event_rx.try_recv().is_err(),
        "later rename/send must not emit events before bulk delete runs"
    );

    let _ = gate_tx.send(());

    let mut order = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !order.contains(&"deleted") || !order.contains(&"updated") {
            match event_rx.recv().await.expect("engine event") {
                CoreEvent::ConversationDeleted { conversation_id }
                    if conversation_id == conv_id =>
                {
                    order.push("deleted");
                }
                CoreEvent::ConversationUpdated { conversation }
                    if conversation.id == conv_id && conversation.title == "After Bulk Delete" =>
                {
                    order.push("updated");
                }
                _ => {}
            }
        }
    })
    .await
    .expect("bulk delete and subsequent rename must both finish");

    assert_eq!(
        order,
        vec!["deleted", "updated"],
        "bulk delete must complete before subsequent per-conversation commands"
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        while state.lanes.lane_count() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("lanes must drain cleanly");
}

#[tokio::test]
async fn overlapping_bulk_conversation_commands_complete_without_deadlock() {
    let (state, mut event_rx) = test_engine_state();
    let (c1, _, _) = seed_two_answers(&state);
    let (c2, _, _) = seed_two_answers(&state);
    let (c3, _, _) = seed_two_answers(&state);
    let folder = shale_core::Folder::new("Target", 0);
    state
        .store
        .create_folder(&folder)
        .expect("create target folder");

    dispatch_command(
        &state,
        WindowCommand {
            window_id: None,
            command: AppCommand::BulkMoveConversationsToFolder {
                conversation_ids: vec![c3, c1, c2, c1],
                folder_id: Some(folder.id),
            },
        },
    );
    dispatch_command(
        &state,
        WindowCommand {
            window_id: None,
            command: AppCommand::BulkPinConversations {
                conversation_ids: vec![c2, c3, c1, c2],
                pinned: true,
            },
        },
    );
    dispatch_command(
        &state,
        WindowCommand {
            window_id: None,
            command: AppCommand::BulkArchiveConversations {
                conversation_ids: vec![c1, c3, c3],
                archived: true,
            },
        },
    );
    dispatch_command(
        &state,
        WindowCommand {
            window_id: None,
            command: AppCommand::BulkDeleteConversations {
                conversation_ids: vec![c3, c2, c1, c3],
            },
        },
    );

    let mut deleted = std::collections::HashSet::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while deleted.len() < 3 {
            if let CoreEvent::ConversationDeleted { conversation_id } =
                event_rx.recv().await.expect("engine event")
            {
                deleted.insert(conversation_id);
            }
        }
    })
    .await
    .expect("overlapping bulk commands must not deadlock");

    assert_eq!(deleted, [c1, c2, c3].into_iter().collect());
    tokio::time::timeout(Duration::from_secs(5), async {
        while state.lanes.lane_count() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all lanes must be reclaimed after overlapping bulk commands");
}

#[tokio::test]
async fn bulk_mutations_skip_conversation_updated_for_deleted_conversations() {
    let (state, mut event_rx) = test_engine_state();
    let (deleted_id, _, _) = seed_two_answers(&state);
    let (live_id, _, _) = seed_two_answers(&state);
    let folder = shale_core::Folder::new("Bulk Folder", 0);
    state
        .store
        .create_folder(&folder)
        .expect("create target folder");

    // Simulate a conversation marked deleted while bulk mutations are in flight.
    state
        .streams
        .lock()
        .expect("lock streams")
        .deleted_conversations
        .insert(deleted_id);

    super::conversations::handle_bulk_move_conversations_to_folder(
        &state,
        vec![deleted_id, live_id],
        Some(folder.id),
    )
    .await;
    super::conversations::handle_bulk_pin_conversations(&state, vec![deleted_id, live_id], true)
        .await;
    super::conversations::handle_bulk_archive_conversations(
        &state,
        vec![deleted_id, live_id],
        true,
    )
    .await;

    let mut updated_ids = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        if let CoreEvent::ConversationUpdated { conversation } = event {
            updated_ids.push(conversation.id);
        }
    }

    assert_eq!(updated_ids, vec![live_id, live_id, live_id]);
    let cached_deleted = state
        .cached_tree_clone(deleted_id)
        .expect("cached tree retained in synthetic test");
    assert_eq!(cached_deleted.conversation().folder_id, None);
    assert!(!cached_deleted.conversation().pinned);
    assert!(!cached_deleted.conversation().archived);
}
