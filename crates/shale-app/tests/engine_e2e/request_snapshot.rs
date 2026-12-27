//! Issue #707: per-message redacted request snapshot capture and lazy loading.

use shale_core::{Conversation, ConversationTree, Message, MessageRequestSnapshot};

use super::helpers::*;
use super::*;

#[tokio::test]
async fn send_message_captures_redacted_request_and_legacy_returns_none() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(500.0, 5, 16))
        .await
        .expect("spawn mock server");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let mut cfg = test_engine_config();
    cfg.auto_detect_local = false;
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        cfg,
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(
        &handle,
        &mut rx,
        mock.base_url_v1(),
        ProviderKind::OpenAiCompatible,
    )
    .await;

    // Seed a historical conversation with no request snapshot row.
    let legacy_conv = Conversation::new("Historical");
    let legacy_conv_id = legacy_conv.id;
    let mut legacy_tree = ConversationTree::new(legacy_conv);
    let legacy_user = legacy_tree
        .insert_message(Message::user(legacy_conv_id, None, "old prompt"))
        .unwrap();
    let legacy_reply = legacy_tree
        .insert_message(Message::assistant(
            legacy_conv_id,
            Some(legacy_user),
            ProviderKind::OpenAiCompatible,
            MOCK_ARENA_MODELS[0].0,
            "old reply",
            MessageStatus::Complete,
        ))
        .unwrap();
    store.save_tree(&legacy_tree).unwrap();

    let win = WindowId::new();
    handle
        .send(AppCommand::LoadMessageRequest {
            window_id: win,
            request_seq: 1,
            conversation_id: legacy_conv_id,
            message_id: legacy_reply,
        })
        .unwrap();
    let legacy_loaded = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::MessageRequestLoaded {
            window_id,
            request_seq,
            conversation_id,
            message_id,
            snapshot,
        } if window_id == win
            && request_seq == 1
            && conversation_id == legacy_conv_id
            && message_id == legacy_reply =>
        {
            Some(snapshot)
        }
        _ => None,
    })
    .await;
    assert!(
        legacy_loaded.is_none(),
        "historical message must fall back to None"
    );

    // Send a new turn containing secrets in both system prompt and user content.
    handle
        .send(AppCommand::CreateConversation {
            title: Some("Inspectable".into()),
            folder_id: None,
            preset_id: None,
            request_id: Some(707),
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
        _ => None,
    })
    .await;

    let params = ModelParams {
        temperature: Some(0.35),
        top_p: Some(0.9),
        max_tokens: Some(256),
        system_prompt: Some("Be concise. Do not leak sk-proj-abcdefghijklmnop1234.".into()),
        ..ModelParams::default()
    };
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Debug Authorization: Bearer my-secret-token-9999 and x-api-key: rawhdrsecret"
                .into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.to_owned(),
            params: params.clone(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let reply_id = recv_until(&mut rx, Duration::from_secs(8), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            ..
        } if conversation_id == conv_id => Some(message_id),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::LoadMessageRequest {
            window_id: win,
            request_seq: 2,
            conversation_id: conv_id,
            message_id: reply_id,
        })
        .unwrap();
    let snapshot: Box<MessageRequestSnapshot> =
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::MessageRequestLoaded {
                window_id,
                request_seq,
                conversation_id,
                message_id,
                snapshot,
            } if window_id == win
                && request_seq == 2
                && conversation_id == conv_id
                && message_id == reply_id =>
            {
                snapshot
            }
            _ => None,
        })
        .await;

    assert_eq!(snapshot.provider, ProviderKind::OpenAiCompatible);
    assert_eq!(snapshot.model, MOCK_ARENA_MODELS[0].0);
    assert_eq!(snapshot.params.temperature, Some(0.35));
    assert_eq!(snapshot.params.top_p, Some(0.9));
    assert_eq!(snapshot.params.max_tokens, Some(256));
    assert_eq!(snapshot.rounds.len(), 1);
    assert!(
        snapshot
            .system_prompt
            .as_deref()
            .unwrap_or("")
            .contains("Be concise.")
    );

    let json = snapshot.to_redacted_pretty_json();
    assert!(!json.contains("sk-proj-abcdefghijklmnop1234"));
    assert!(!json.contains("my-secret-token-9999"));
    assert!(!json.contains("rawhdrsecret"));
    assert!(json.contains("[REDACTED"));
}

#[tokio::test]
async fn scrubs_prefixless_active_api_key_and_mcp_secret_from_request_snapshot() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(500.0, 5, 16))
        .await
        .expect("spawn mock server");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let mut cfg = test_engine_config();
    cfg.auto_detect_local = false;
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        cfg,
    );
    wait_bootstrap(&mut rx).await;

    let base_url = mock.base_url_v1();
    let mut provider_cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    provider_cfg.base_url = base_url.clone();
    provider_cfg.enabled = true;
    handle
        .send(AppCommand::SaveProviderConfig {
            config: provider_cfg,
        })
        .unwrap();
    let saved_cfg = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .into_iter()
            .find(|p| p.kind == ProviderKind::OpenAiCompatible && p.base_url == base_url),
        _ => None,
    })
    .await;
    let provider_id = saved_cfg.id;
    let account = saved_cfg.keychain_account;

    let prefixless_api_key = "proxy_opaque_9f8e7d6c5b4a";
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenAiCompatible,
            account,
            api_key: shale_core::SecretKey::new(prefixless_api_key),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => Some(()),
        _ => None,
    })
    .await;

    // Also store a configured MCP server with a prefix-less env secret.
    let mcp_secret = "mcp_custom_opaque_z9y8x7w6";
    let mut env = std::collections::BTreeMap::new();
    env.insert("CUSTOM_FOO".to_owned(), mcp_secret.to_owned());
    store
        .upsert_mcp_server(&shale_core::McpServerConfig {
            id: "snap-mcp".to_owned(),
            name: "Snap MCP".to_owned(),
            transport: shale_core::McpTransport::Stdio {
                command: "echo".to_owned(),
                args: Vec::new(),
                env,
            },
            enabled: false,
            tool_timeout_secs: None,
        })
        .unwrap();

    handle
        .send(AppCommand::CreateConversation {
            title: Some("ExactScrub".into()),
            folder_id: None,
            preset_id: None,
            request_id: Some(967),
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
        _ => None,
    })
    .await;

    let content = format!(
        "Echoed {prefixless_api_key} and {mcp_secret}\n\
         {{\"token\":\"bare_json_tok\",\"apiKey\":\"camel_api_key\"}}\n\
         OPENAI_API_KEY=env_opaque_val\n\
         Configure Bearer Token or Basic Auth"
    );
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content,
            attachments: Vec::new(),
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.to_owned(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let reply_id = recv_until(&mut rx, Duration::from_secs(8), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            ..
        } if conversation_id == conv_id => Some(message_id),
        _ => None,
    })
    .await;

    let win = WindowId::new();
    handle
        .send(AppCommand::LoadMessageRequest {
            window_id: win,
            request_seq: 9,
            conversation_id: conv_id,
            message_id: reply_id,
        })
        .unwrap();
    let snapshot: Box<MessageRequestSnapshot> =
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::MessageRequestLoaded {
                window_id,
                request_seq,
                conversation_id,
                message_id,
                snapshot,
            } if window_id == win
                && request_seq == 9
                && conversation_id == conv_id
                && message_id == reply_id =>
            {
                snapshot
            }
            _ => None,
        })
        .await;

    let json = snapshot.to_redacted_pretty_json();
    assert!(!json.contains(prefixless_api_key), "{json}");
    assert!(!json.contains(mcp_secret), "{json}");
    assert!(!json.contains("bare_json_tok"), "{json}");
    assert!(!json.contains("camel_api_key"), "{json}");
    assert!(!json.contains("env_opaque_val"), "{json}");
    assert!(json.contains("Bearer Token"), "{json}");
    assert!(json.contains("Basic Auth"), "{json}");
    assert!(json.contains("[REDACTED]"), "{json}");
}
