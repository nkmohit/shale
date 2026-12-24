use shale_core::{ConversationId, MessageId, ProviderId, ReturnedPromptSource};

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
) -> Vec<(&'static str, AppCommand, HeldBack)> {
    let model_id = || "mock-model".to_owned();
    let params = ModelParams::default;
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
                targets: vec![arena_target(provider_id), arena_target(provider_id)],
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
                all_requests(conversation_id, user_id, assistant_id, provider_id)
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
