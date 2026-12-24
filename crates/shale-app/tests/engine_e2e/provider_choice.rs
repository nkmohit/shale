use shale_core::{
    Conversation, ConversationId, Message, MessageId, ProviderId, ReturnedPromptSource,
};

use super::helpers::*;
use super::*;

const KIND: ProviderKind = ProviderKind::OpenAiCompatible;

/// What the user sees when a request is held back.
#[derive(Debug, PartialEq)]
enum HeldBack {
    /// The prompt is returned and a notification asks for a provider.
    Returned(ReturnedPromptSource, String),
    /// A notification asks for a provider. There is no typed text to return.
    Asked,
    /// The Quick Ask card shows the question and keeps its prompt.
    QuickAskError,
}

fn arena_target(provider_id: Option<ProviderId>) -> ArenaTarget {
    ArenaTarget {
        provider_id,
        provider_kind: KIND,
        model_id: "mock-model".into(),
        params: ModelParams::default(),
    }
}

/// Every kind of request that can carry a prompt to a provider.
fn all_requests(
    conversation_id: ConversationId,
    user_id: MessageId,
    assistant_id: MessageId,
    provider_id: Option<ProviderId>,
    local_only: bool,
) -> Vec<(&'static str, AppCommand, HeldBack)> {
    let model_id = || "mock-model".to_owned();
    let params = || ModelParams {
        local_only,
        ..ModelParams::default()
    };
    let chat = |editing_message_id| ReturnedPromptSource::Chat {
        conversation_id,
        editing_message_id,
    };
    let send = |content: &str, parent_id| AppCommand::SendMessage {
        conversation_id,
        parent_id,
        content: content.into(),
        attachments: Vec::new(),
        provider_id,
        provider: KIND,
        model_id: model_id(),
        params: params(),
        use_knowledge: false,
    };
    vec![
        (
            "send",
            send("secret", None),
            HeldBack::Returned(chat(None), "secret".into()),
        ),
        (
            "continue",
            send("Continue", Some(assistant_id)),
            HeldBack::Returned(chat(None), "Continue".into()),
        ),
        (
            "edit",
            AppCommand::EditAndBranch {
                conversation_id,
                target_message_id: user_id,
                new_content: "edited".into(),
                attachments: Vec::new(),
                provider_id,
                provider: KIND,
                model_id: model_id(),
                params: params(),
                use_knowledge: false,
            },
            HeldBack::Returned(chat(Some(user_id)), "edited".into()),
        ),
        (
            "regenerate",
            AppCommand::Regenerate {
                conversation_id,
                assistant_message_id: assistant_id,
                provider_id,
                provider: KIND,
                model_id: model_id(),
                params: params(),
                use_knowledge: false,
            },
            HeldBack::Asked,
        ),
        (
            "title",
            AppCommand::RegenerateTitle {
                conversation_id,
                provider_id,
                provider: KIND,
                model_id: model_id(),
                local_only,
            },
            HeldBack::Asked,
        ),
        (
            "summary",
            AppCommand::CompactBranch {
                conversation_id,
                pivot_message_id: None,
                provider_id,
                provider: KIND,
                model_id: model_id(),
                params: params(),
            },
            HeldBack::Asked,
        ),
        (
            "quick ask",
            AppCommand::RunQuickAsk {
                window_id: shale_core::WindowId::new(),
                request_id: 7,
                prompt: "secret".into(),
                provider_id,
                provider: KIND,
                model_id: model_id(),
                params: params(),
            },
            HeldBack::QuickAskError,
        ),
        (
            "arena",
            AppCommand::RunArena {
                prompt: "secret".into(),
                targets: vec![
                    ArenaTarget {
                        params: params(),
                        ..arena_target(provider_id)
                    };
                    2
                ],
            },
            HeldBack::Returned(ReturnedPromptSource::Arena, "secret".into()),
        ),
    ]
}

/// With two cards of one kind, a request that names neither goes to neither, whichever card
/// comes first in the list.
#[tokio::test]
async fn unclear_card_holds_back_every_kind_of_request() {
    for names in [["A", "B"], ["B", "A"]] {
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
        let mut servers = Vec::new();
        let mut cards = Vec::new();
        for name in names {
            let server = spawn_mock_server(MockServerConfig::ephemeral(400.0, 1, 4))
                .await
                .expect("spawn mock server");
            let mut card = ProviderConfig::for_kind(KIND);
            card.display_name = name.into();
            card.base_url = server.base_url_v1();
            // Only one card is enabled. That must not make it the answer.
            card.enabled = cards.is_empty();
            store.upsert_provider_config(&card).unwrap();
            servers.push(server);
            cards.push(card);
        }
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store.clone(),
            secrets,
            test_engine_config(),
        );
        wait_bootstrap(&mut rx).await;

        // A short prompt, so that no background title request follows.
        let conversation_id = ConversationId::new();
        handle
            .send(AppCommand::SendMessage {
                conversation_id,
                parent_id: None,
                content: "hello".into(),
                attachments: Vec::new(),
                provider_id: Some(cards[0].id),
                provider: KIND,
                model_id: "mock-model".into(),
                params: ModelParams::default(),
                use_knowledge: false,
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(5), |ev| {
            matches!(ev, CoreEvent::StreamFinished { .. }).then_some(())
        })
        .await;
        let served = || [servers[0].requests_served(), servers[1].requests_served()];
        assert_eq!(served(), [1, 0], "an exact ID picks its own card");

        let before = store.load_tree(conversation_id).unwrap();
        let assistant_id = before.conversation().active_leaf.unwrap();
        let user_id = before.get(assistant_id).unwrap().parent_id.unwrap();

        for provider_id in [None, Some(ProviderId::new()), Some(ProviderId::UNRESOLVED)] {
            for (label, command, expected) in
                all_requests(conversation_id, user_id, assistant_id, provider_id, false)
            {
                handle.send(command).unwrap();
                let mut returned = None;
                let outcome = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
                    CoreEvent::PromptReturned {
                        source, content, ..
                    } => {
                        returned = Some(HeldBack::Returned(source, content));
                        None
                    }
                    CoreEvent::Notification { title, .. } if title == "Choose a Provider" => {
                        Some(returned.take().unwrap_or(HeldBack::Asked))
                    }
                    CoreEvent::QuickAskError { .. } => Some(HeldBack::QuickAskError),
                    _ => None,
                })
                .await;
                assert_eq!(outcome, expected, "{label}");
                assert_eq!(served(), [1, 0], "{label} reached a server");
            }
        }
        let after = store.load_tree(conversation_id).unwrap();
        assert_eq!(
            after.all_messages().count(),
            before.all_messages().count(),
            "a held back request must not leave messages behind"
        );
        assert_eq!(after.conversation().active_leaf, Some(assistant_id));

        // In Arena, an unclear column holds back only itself and says why.
        handle
            .send(AppCommand::RunArena {
                prompt: "hello".into(),
                targets: vec![arena_target(None), arena_target(Some(cards[1].id))],
            })
            .unwrap();
        let mut statuses = [None, None];
        recv_until(&mut rx, Duration::from_secs(5), |ev| {
            if let CoreEvent::ArenaColumnFinished {
                column_index,
                status,
                ..
            } = ev
            {
                statuses[column_index] = Some(status);
            }
            statuses.iter().all(Option::is_some).then_some(())
        })
        .await;
        assert!(matches!(
            statuses,
            [Some(MessageStatus::Error(_)), Some(MessageStatus::Complete)]
        ));
        assert_eq!(served(), [1, 1]);

        // Once the other card is removed, the one that is left must not take over.
        handle
            .send(AppCommand::DeleteProviderConfig {
                provider_id: cards[1].id,
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(5), |ev| {
            matches!(ev, CoreEvent::ProvidersUpdated { .. }).then_some(())
        })
        .await;
        handle
            .send(AppCommand::RegenerateTitle {
                conversation_id,
                provider_id: Some(cards[1].id),
                provider: KIND,
                model_id: "mock-model".into(),
                local_only: false,
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(5), |ev| {
            matches!(ev, CoreEvent::Notification { title, .. } if title == "Choose a Provider")
                .then_some(())
        })
        .await;
        assert_eq!(served(), [1, 1]);

        handle.shutdown();
        for server in servers {
            server.shutdown().await;
        }
    }
}

/// The columns say which card they ran on, so another window can run them again.
#[tokio::test]
async fn arena_columns_carry_the_card_they_ran_on() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let server = spawn_mock_server(MockServerConfig::ephemeral(400.0, 1, 4))
        .await
        .expect("spawn mock server");
    let mut card = ProviderConfig::for_kind(KIND);
    card.display_name = "Local".into();
    card.base_url = server.base_url_v1();
    store.upsert_provider_config(&card).unwrap();
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    // The only card with a URL is still found without an ID.
    handle
        .send(AppCommand::RunArena {
            prompt: "hello".into(),
            targets: vec![arena_target(None), arena_target(Some(card.id))],
        })
        .unwrap();
    let ids = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ArenaStarted { session } => Some(
            session
                .columns
                .iter()
                .map(|c| c.provider_id)
                .collect::<Vec<_>>(),
        ),
        _ => None,
    })
    .await;
    assert_eq!(ids, [Some(card.id), Some(card.id)]);

    handle.shutdown();
    server.shutdown().await;
}

/// Whatever a window asks for, the engine keeps a chat that ran locally off a hosted card until
/// the user has chosen a hosted model for it.
#[tokio::test]
async fn local_chat_reaches_a_hosted_card_only_after_the_user_chose_it() {
    // `is_recorded` is false for a chat from an older version, which stored only its answers.
    for is_recorded in [true, false] {
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
        let server = spawn_mock_server(MockServerConfig::ephemeral(400.0, 1, 4))
            .await
            .expect("spawn mock server");
        let mut hosted = ProviderConfig::for_kind(KIND);
        hosted.display_name = "Hosted".into();
        // Another spelling of 127.0.0.1. It is not plainly local, so it counts as hosted.
        hosted.base_url = server.base_url_v1().replace("127.0.0.1", "2130706433");
        assert_eq!(hosted.endpoint_class(), shale_core::EndpointClass::Hosted);
        store.upsert_provider_config(&hosted).unwrap();

        let mut conversation = Conversation::new("Private");
        let conversation_id = conversation.id;
        let binding = |provider_id, provider, endpoint, chosen_by_user| shale_core::ModelBinding {
            provider_id: Some(provider_id),
            provider,
            model_id: "mock-model".into(),
            endpoint: Some(endpoint),
            scanned_url: None,
            chosen_by_user,
        };
        if is_recorded {
            conversation.model_binding = Some(binding(
                ProviderId::new(),
                ProviderKind::Ollama,
                shale_core::EndpointClass::Local,
                true,
            ));
            conversation.model_params = Some(ModelParams::default());
        }
        let mut tree = shale_core::ConversationTree::new(conversation);
        let user_id = tree
            .insert_message(Message::user(conversation_id, None, "secret"))
            .unwrap();
        let assistant_id = tree
            .insert_message(Message::assistant(
                conversation_id,
                Some(user_id),
                ProviderKind::Ollama,
                "mock-model",
                "answer",
                MessageStatus::Complete,
            ))
            .unwrap();
        store.save_tree(&tree).unwrap();

        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store.clone(),
            secrets,
            test_engine_config(),
        );
        wait_bootstrap(&mut rx).await;

        let requests = all_requests(
            conversation_id,
            user_id,
            assistant_id,
            Some(hosted.id),
            false,
        );
        for (label, command, _) in requests
            .into_iter()
            .filter(|(label, ..)| !matches!(*label, "quick ask" | "arena"))
        {
            handle.send(command).unwrap();
            let message = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
                CoreEvent::Notification { title, message, .. } if title == "Choose a Provider" => {
                    Some(message)
                }
                _ => None,
            })
            .await;
            assert!(
                message.contains("This chat ran on this computer"),
                "{label}"
            );
            assert_eq!(server.requests_served(), 0, "{label} reached the server");
        }
        assert_eq!(
            store
                .load_tree(conversation_id)
                .unwrap()
                .all_messages()
                .count(),
            2
        );

        handle
            .send(AppCommand::SetConversationSelection {
                conversation_id,
                preset_id: None,
                model: binding(hosted.id, KIND, shale_core::EndpointClass::Hosted, true),
                params: ModelParams::default(),
            })
            .unwrap();
        let (_, send, _) = all_requests(
            conversation_id,
            user_id,
            assistant_id,
            Some(hosted.id),
            false,
        )
        .remove(0);
        handle.send(send).unwrap();
        recv_until(&mut rx, Duration::from_secs(5), |ev| {
            matches!(
                ev,
                CoreEvent::StreamFinished {
                    status: MessageStatus::Complete,
                    ..
                }
            )
            .then_some(())
        })
        .await;
        assert_eq!(server.requests_served(), 1);

        handle.shutdown();
        server.shutdown().await;
    }
}

/// A request marked as local only is refused if its card points to a hosted service. The window
/// checks this too, but the address may have changed since.
#[tokio::test]
async fn local_only_requests_never_go_to_a_hosted_card() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let mut card = ProviderConfig::for_kind(KIND);
    card.base_url = "https://api.example.invalid/v1".into();
    store.upsert_provider_config(&card).unwrap();

    let mut tree = shale_core::ConversationTree::new(shale_core::Conversation::new("Private"));
    let conversation_id = tree.conversation().id;
    let user_id = tree
        .insert_message(shale_core::Message::user(conversation_id, None, "hello"))
        .unwrap();
    let assistant_id = tree
        .insert_message(shale_core::Message::assistant(
            conversation_id,
            Some(user_id),
            KIND,
            "mock-model",
            "Hi",
            MessageStatus::Complete,
        ))
        .unwrap();
    store.save_tree(&tree).unwrap();
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    for (label, command, _) in
        all_requests(conversation_id, user_id, assistant_id, Some(card.id), true)
    {
        handle.send(command).unwrap();
        let reason = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::Notification { title, message, .. } if title == "Choose a Provider" => {
                Some(message)
            }
            CoreEvent::QuickAskError { error, .. } => Some(error),
            _ => None,
        })
        .await;
        assert!(reason.contains("Local Private"), "{label}: {reason}");
    }
    let after = store.load_tree(conversation_id).unwrap();
    assert_eq!(after.all_messages().count(), 2, "nothing was stored");
    handle.shutdown();
}

/// The window must learn that its choice was not stored, or it would ignore other windows.
#[tokio::test]
async fn a_selection_that_cannot_be_saved_is_reported_with_its_values() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    let missing = ConversationId::new();
    let sent = shale_core::ModelBinding {
        provider_id: None,
        provider: ProviderKind::Ollama,
        model_id: "picked".into(),
        endpoint: None,
        scanned_url: None,
        chosen_by_user: true,
    };
    handle
        .send(AppCommand::SetConversationSelection {
            conversation_id: missing,
            preset_id: None,
            model: sent.clone(),
            params: ModelParams::default(),
        })
        .unwrap();
    let model = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationSelectionNotSaved {
            conversation_id,
            model,
            ..
        } if conversation_id == missing => Some(model),
        _ => None,
    })
    .await;
    assert_eq!(*model, sent);
    handle.shutdown();
}
