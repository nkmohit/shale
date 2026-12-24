use shale_core::{Conversation, ConversationId, Message, MessageId, ProviderId};

use super::helpers::*;
use super::*;

const KIND: ProviderKind = ProviderKind::OpenAiCompatible;

/// What the user sees when a request is held back.
#[derive(Debug, PartialEq)]
enum HeldBack {
    /// The message goes back to the draft of its chat and a notification asks for a provider.
    MessageReturned(&'static str),
    /// The edit goes back to its composer and a notification asks for a provider.
    EditReturned(String),
    /// The Arena prompt goes back to its composer and a notification asks for a provider.
    ArenaReturned(String),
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
    let send = |content: &str, parent_id| AppCommand::SendMessage {
        preset_id: shale_core::ActivePreset::None,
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
            HeldBack::MessageReturned("secret"),
        ),
        (
            "continue",
            send("Continue", Some(assistant_id)),
            HeldBack::MessageReturned("Continue"),
        ),
        (
            "edit",
            AppCommand::EditAndBranch {
                preset_id: shale_core::ActivePreset::None,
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
            HeldBack::EditReturned("edited".into()),
        ),
        (
            "regenerate",
            AppCommand::Regenerate {
                preset_id: shale_core::ActivePreset::None,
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
                window_id: WindowId::new(),
                prompt: "secret".into(),
                targets: vec![
                    ArenaTarget {
                        params: params(),
                        ..arena_target(provider_id)
                    };
                    2
                ],
            },
            HeldBack::ArenaReturned("secret".into()),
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
                preset_id: shale_core::ActivePreset::None,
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
                    CoreEvent::SendRejected { .. } => {
                        let draft = store.composer_draft(Some(conversation_id)).unwrap();
                        // The draft can also hold messages that came back before.
                        let text = ["secret", "Continue"]
                            .into_iter()
                            .find(|text| draft.text.ends_with(text));
                        returned = text.map(HeldBack::MessageReturned);
                        None
                    }
                    CoreEvent::EditRejected { content, .. } => {
                        returned = Some(HeldBack::EditReturned(content));
                        None
                    }
                    CoreEvent::ArenaPromptReturned { prompt, .. } => {
                        returned = Some(HeldBack::ArenaReturned(prompt));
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
                window_id: WindowId::new(),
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
            window_id: WindowId::new(),
            prompt: "hello".into(),
            targets: vec![arena_target(None), arena_target(Some(card.id))],
        })
        .unwrap();
    let ids = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ArenaStarted { session, .. } => Some(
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

/// A hosted and a local address of one mock server, and a card that points to the hosted one.
fn card_with_two_addresses(server: &shale_bench::MockServerHandle) -> (ProviderConfig, String) {
    let local_url = server.base_url_v1();
    let mut card = ProviderConfig::for_kind(KIND);
    card.display_name = "Mine".into();
    // Another spelling of 127.0.0.1. It is not plainly local, so it counts as hosted.
    card.base_url = local_url.replace("127.0.0.1", "2130706433");
    assert_eq!(card.endpoint_class(), shale_core::EndpointClass::Hosted);
    (card, local_url)
}

async fn save_card(
    handle: &shale_app::EngineHandle,
    rx: &mut CoreEventReceiver,
    card: &ProviderConfig,
) {
    handle
        .send(AppCommand::SaveProviderConfig {
            config: card.clone(),
        })
        .unwrap();
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .iter()
            .any(|p| p.id == card.id && p.base_url == card.base_url)
            .then_some(()),
        _ => None,
    })
    .await;
}

/// A turn on a local address marks the chat as local, although its provider and model stay the
/// same. Editing the address back does not send the local part to the hosted service.
#[tokio::test]
async fn a_turn_on_an_edited_local_address_keeps_the_chat_local() {
    use shale_core::EndpointClass;

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let server = spawn_mock_server(MockServerConfig::ephemeral(400.0, 1, 4))
        .await
        .expect("spawn mock server");
    let (hosted, local_url) = card_with_two_addresses(&server);
    let local = ProviderConfig {
        base_url: local_url,
        ..hosted.clone()
    };
    store.upsert_provider_config(&hosted).unwrap();

    // The chat only started with the default model. Nobody picked one in it.
    let started_with = shale_core::ModelBinding {
        provider_id: Some(hosted.id),
        provider: KIND,
        model_id: "mock-model".into(),
        endpoint: Some(EndpointClass::Hosted),
        scanned_url: None,
        chosen_by_user: false,
    };
    let mut conversation = Conversation::new("Mine");
    conversation.model_binding = Some(started_with.clone());
    conversation.model_params = Some(ModelParams::default());
    let conversation_id = conversation.id;
    let mut tree = shale_core::ConversationTree::new(conversation);
    let user_id = tree
        .insert_message(Message::user(conversation_id, None, "hello"))
        .unwrap();
    let assistant_id = tree
        .insert_message(Message::assistant(
            conversation_id,
            Some(user_id),
            KIND,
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
    let requests = || {
        all_requests(
            conversation_id,
            user_id,
            assistant_id,
            Some(hosted.id),
            false,
        )
    };

    save_card(&handle, &mut rx, &local).await;
    handle.send(requests().remove(0).1).unwrap();
    let mut reported = None;
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation } => {
            reported = conversation.model_binding;
            None
        }
        CoreEvent::StreamFinished { .. } => Some(()),
        _ => None,
    })
    .await;
    let reported = reported.expect("the windows learn the new value");
    assert_eq!(reported.endpoint, Some(EndpointClass::Local));
    assert!(!reported.chosen_by_user);
    assert_eq!(server.requests_served(), 1);

    // A window that has not heard of that turn changes a parameter. That is no choice.
    handle
        .send(AppCommand::SetConversationSelection {
            conversation_id,
            preset_id: None,
            model: started_with.clone(),
            params: ModelParams {
                temperature: Some(0.5),
                ..ModelParams::default()
            },
        })
        .unwrap();
    save_card(&handle, &mut rx, &hosted).await;
    let continue_reply = AppCommand::ContinueReply {
        preset_id: shale_core::ActivePreset::None,
        conversation_id,
        assistant_message_id: assistant_id,
        provider_id: Some(hosted.id),
        params: ModelParams::default(),
        use_knowledge: false,
    };
    for (label, command, _) in requests()
        .into_iter()
        .chain([("continue reply", continue_reply, HeldBack::Asked)])
        .filter(|(label, ..)| !matches!(*label, "quick ask" | "arena"))
    {
        handle.send(command).unwrap();
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::Notification { title, message, .. } if title == "Choose a Provider" => {
                assert!(
                    message.contains("This chat ran on this computer"),
                    "{label}"
                );
                Some(())
            }
            _ => None,
        })
        .await;
        assert_eq!(server.requests_served(), 1, "{label} reached the server");
    }

    // Picking the same model by hand is a choice.
    handle
        .send(AppCommand::SetConversationSelection {
            conversation_id,
            preset_id: None,
            model: shale_core::ModelBinding {
                chosen_by_user: true,
                ..started_with
            },
            params: ModelParams::default(),
        })
        .unwrap();
    handle.send(requests().remove(0).1).unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::StreamFinished { .. }).then_some(())
    })
    .await;
    assert_eq!(server.requests_served(), 2);

    handle.shutdown();
    server.shutdown().await;
}

/// "Continue" on a local address marks the chat as local too, and leaves its model as it is.
#[tokio::test]
async fn a_reply_continued_on_a_local_address_keeps_the_chat_local() {
    continue_on_a_local_address(None, Some(ModelParams::default())).await;
}

/// An imported private chat has no parameters. Its preset says that it is private.
#[tokio::test]
async fn a_continued_reply_does_not_give_an_imported_chat_default_parameters() {
    continue_on_a_local_address(Some(shale_core::LOCAL_PRIVATE_PRESET_ID), None).await;
}

async fn continue_on_a_local_address(
    preset_id: Option<shale_core::PresetId>,
    model_params: Option<ModelParams>,
) {
    use shale_core::EndpointClass;

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let server = spawn_mock_server(MockServerConfig::ephemeral(400.0, 1, 4))
        .await
        .expect("spawn mock server");
    let (hosted, local_url) = card_with_two_addresses(&server);
    let local = ProviderConfig {
        base_url: local_url,
        ..hosted.clone()
    };
    store.upsert_provider_config(&local).unwrap();
    let binding = shale_core::ModelBinding {
        provider_id: Some(hosted.id),
        provider: KIND,
        model_id: "another-model".into(),
        endpoint: Some(EndpointClass::Hosted),
        scanned_url: None,
        chosen_by_user: false,
    };
    let mut conversation = Conversation::new("Mine");
    conversation.model_binding = Some(binding.clone());
    conversation.preset_id = preset_id;
    conversation.model_params = model_params.clone();
    let conversation_id = conversation.id;
    let mut tree = shale_core::ConversationTree::new(conversation);
    let user_id = tree
        .insert_message(Message::user(conversation_id, None, "hello"))
        .unwrap();
    let assistant_id = tree
        .insert_message(Message::assistant(
            conversation_id,
            Some(user_id),
            KIND,
            "mock-model",
            "Half a sen",
            MessageStatus::EndedEarly(shale_core::StopReason::OutputLimit),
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

    handle
        .send(AppCommand::ContinueReply {
            preset_id: shale_core::ActivePreset::None,
            conversation_id,
            assistant_message_id: assistant_id,
            provider_id: Some(local.id),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    let mut reported = None;
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation } => {
            reported = conversation.model_binding;
            None
        }
        CoreEvent::StreamFinished { .. } => Some(()),
        _ => None,
    })
    .await;
    let marked = shale_core::ModelBinding {
        endpoint: Some(EndpointClass::Local),
        ..binding
    };
    assert_eq!(reported, Some(marked.clone()));
    let stored = store.get_conversation(conversation_id).unwrap();
    assert_eq!(stored.model_binding, Some(marked));
    assert_eq!(stored.model_params, model_params);
    assert_eq!(stored.preset_id, preset_id);
    assert_eq!(server.requests_served(), 1);

    save_card(&handle, &mut rx, &hosted).await;
    let (_, send, _) = all_requests(
        conversation_id,
        user_id,
        assistant_id,
        Some(hosted.id),
        false,
    )
    .remove(0);
    handle.send(send).unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification { title, message, .. } if title == "Choose a Provider" => {
            assert!(message.contains("This chat ran on this computer"));
            Some(())
        }
        _ => None,
    })
    .await;
    assert_eq!(server.requests_served(), 1);
    handle.shutdown();
    server.shutdown().await;
}

/// The automatic title goes to the address that answered, also if the card was edited while the
/// answer was still streaming.
#[tokio::test]
async fn automatic_title_uses_the_client_that_answered() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    // The answer takes about two seconds, which leaves time to edit the card.
    let answering = spawn_mock_server(MockServerConfig::ephemeral(20.0, 1, 40))
        .await
        .expect("spawn mock server");
    let other = spawn_mock_server(MockServerConfig::ephemeral(400.0, 1, 4))
        .await
        .expect("spawn mock server");
    let mut card = ProviderConfig::for_kind(KIND);
    card.display_name = "Mine".into();
    card.base_url = answering.base_url_v1();
    store.upsert_provider_config(&card).unwrap();
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::SendMessage {
            preset_id: shale_core::ActivePreset::None,
            conversation_id: ConversationId::new(),
            parent_id: None,
            content: "Please compare these two private contracts for me".into(),
            attachments: Vec::new(),
            provider_id: Some(card.id),
            provider: KIND,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::StreamDelta { .. }).then_some(())
    })
    .await;
    let (hosted, _) = card_with_two_addresses(&other);
    card.base_url = hosted.base_url;
    let mut is_finished = false;
    handle
        .send(AppCommand::SaveProviderConfig {
            config: card.clone(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished { .. } => {
            is_finished = true;
            None
        }
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .iter()
            .any(|p| p.id == card.id && p.base_url == card.base_url)
            .then_some(()),
        _ => None,
    })
    .await;
    assert!(!is_finished, "the card must change during the answer");

    tokio::time::timeout(Duration::from_secs(10), async {
        while answering.requests_served() + other.requests_served() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a title request follows the first answer");
    assert_eq!(answering.requests_served(), 2);
    assert_eq!(other.requests_served(), 0);

    handle.shutdown();
    answering.shutdown().await;
    other.shutdown().await;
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
