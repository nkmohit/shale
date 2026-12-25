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
