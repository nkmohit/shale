use super::*;

#[tokio::test]
async fn mid_stream_conversation_switch_away_and_back_drops_zero_tokens() {
    let gate_after_first = Arc::new(Notify::new());
    let gate_after_middle = Arc::new(Notify::new());
    let middle_sent = Arc::new(Notify::new());

    let scripts = vec![ScriptedResponse {
        steps: vec![
            SseStep::Delta {
                text: "Alpha ",
                reasoning: Some("Think-1 "),
            },
            SseStep::Delta {
                text: "Beta ",
                reasoning: None,
            },
            SseStep::WaitGate(Arc::clone(&gate_after_first)),
            SseStep::Delta {
                text: "Gamma ",
                reasoning: Some("Think-2 "),
            },
            SseStep::Delta {
                text: "Delta ",
                reasoning: None,
            },
            SseStep::Signal(Arc::clone(&middle_sent)),
            SseStep::WaitGate(Arc::clone(&gate_after_middle)),
            SseStep::Delta {
                text: "Epsilon",
                reasoning: Some("Think-3"),
            },
        ],
    }];

    let (base_url, _reqs, server_task) = spawn_gated_sse_server(scripts).await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    // Huge 60s persist interval proves we never rely on the 500ms timer.
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    let mut ui = ShaleUiState::default();

    // Create Conversation A and Conversation B.
    handle
        .send(AppCommand::CreateConversation {
            title: Some("Conv A".into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .expect("create A");
    let conv_a = recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let found = match &ev {
            CoreEvent::ConversationCreated { tree, .. }
                if tree.conversation().title == "Conv A" =>
            {
                Some(tree.conversation().id)
            }
            _ => None,
        };
        ui.apply_core_event(ev);
        found
    })
    .await;

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Conv B".into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .expect("create B");
    let conv_b = recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let found = match &ev {
            CoreEvent::ConversationCreated { tree, .. }
                if tree.conversation().title == "Conv B" =>
            {
                Some(tree.conversation().id)
            }
            _ => None,
        };
        ui.apply_core_event(ev);
        found
    })
    .await;

    // Select Conversation A and start streaming.
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_a,
        })
        .expect("select A");
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let matched = matches!(
            &ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_a
        );
        ui.apply_core_event(ev);
        matched.then_some(())
    })
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_a,
            parent_id: None,
            content: "Stream across switches".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send message");

    // Wait until UI sees "Alpha Beta " on A.
    let msg_a_id = recv_until(&mut rx, Duration::from_secs(3), |ev| {
        ui.apply_core_event(ev);
        let tree = ui.active_tree.as_ref()?;
        if tree.conversation().id != conv_a {
            return None;
        }
        let assistant = tree
            .current_active_path()
            .into_iter()
            .find(|m| m.role == shale_core::Role::Assistant)?;
        (assistant.content == "Alpha Beta ").then_some(assistant.id)
    })
    .await;

    // Switch away to Conversation B before the 60s checkpoint ever fires.
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_b,
        })
        .expect("select B");
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let matched = matches!(
            &ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_b
        );
        ui.apply_core_event(ev);
        matched.then_some(())
    })
    .await;

    // Switching away must have flushed buffered tokens to SQLite already!
    let flushed_in_db = store.get_message(msg_a_id).expect("get msg A");
    assert_eq!(
        flushed_in_db.content, "Alpha Beta ",
        "switching away mid-stream must flush buffered tokens without waiting for 500ms interval"
    );

    // Release middle tokens ("Gamma Delta ") while UI is still viewing Conversation B.
    let middle_waiter = middle_sent.notified();
    gate_after_first.notify_one();
    tokio::time::timeout(Duration::from_secs(3), middle_waiter)
        .await
        .expect("middle chunks sent");

    // Wait until engine emits the Delta containing "Delta " (which UI ignores while on B).
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let saw_delta = matches!(
            &ev,
            CoreEvent::StreamDelta {
                conversation_id,
                text_delta,
                ..
            } if *conversation_id == conv_a && text_delta.contains("Delta")
        );
        ui.apply_core_event(ev);
        saw_delta.then_some(())
    })
    .await;

    // Switch back to Conversation A mid-stream!
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_a,
        })
        .expect("select A back");
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let matched = matches!(
            &ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_a
        );
        ui.apply_core_event(ev);
        matched.then_some(())
    })
    .await;

    // UI must already have every single token emitted while away!
    let mid_content = ui
        .active_tree
        .as_ref()
        .and_then(|t| t.get(msg_a_id))
        .map(|m| (m.content.clone(), m.reasoning.clone()))
        .expect("msg A in UI");
    assert_eq!(
        mid_content.0, "Alpha Beta Gamma Delta ",
        "switching back mid-stream must overlay live buffer with zero dropped or duplicated tokens"
    );
    assert_eq!(
        mid_content.1.as_deref(),
        Some("Think-1 Think-2 "),
        "switching back mid-stream must also overlay live reasoning buffer"
    );

    // Release final chunk and complete stream.
    gate_after_middle.notify_one();
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let done = matches!(
            &ev,
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                status: MessageStatus::Complete,
                ..
            } if *conversation_id == conv_a && *message_id == msg_a_id
        );
        ui.apply_core_event(ev);
        done.then_some(())
    })
    .await;

    let final_ui_msg = ui
        .active_tree
        .as_ref()
        .and_then(|t| t.get(msg_a_id))
        .expect("final msg A in UI");
    assert_eq!(final_ui_msg.content, "Alpha Beta Gamma Delta Epsilon");
    assert_eq!(
        final_ui_msg.reasoning.as_deref(),
        Some("Think-1 Think-2 Think-3")
    );
    assert_eq!(final_ui_msg.status, MessageStatus::Complete);

    let final_db_msg = store.get_message(msg_a_id).expect("final msg A in SQLite");
    assert_eq!(final_db_msg.content, "Alpha Beta Gamma Delta Epsilon");
    assert_eq!(
        final_db_msg.reasoning.as_deref(),
        Some("Think-1 Think-2 Think-3")
    );
    assert_eq!(final_db_msg.status, MessageStatus::Complete);

    handle.shutdown();
    server_task.abort();
}

#[tokio::test]
async fn rapid_repeated_conversation_switching_under_continuous_stream_has_zero_drops_or_dupes() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(120.0, 2, 48))
        .await
        .expect("spawn mock server");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock.base_url_v1()).await;

    let mut ui = ShaleUiState::default();

    let conv_a = Conversation::new("Rapid A");
    let conv_a_id = conv_a.id;
    store.create_conversation(&conv_a).expect("create A");
    let conv_b = Conversation::new("Rapid B");
    let conv_b_id = conv_b.id;
    store.create_conversation(&conv_b).expect("create B");

    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_a_id,
        })
        .expect("select A");
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let matched = matches!(
            &ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_a_id
        );
        ui.apply_core_event(ev);
        matched.then_some(())
    })
    .await;

    let model = MOCK_ARENA_MODELS[0].0.to_owned();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_a_id,
            parent_id: None,
            content: "Stream while switching rapidly".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: model.clone(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send");

    // Fire 8 rapid B -> A switch pairs while tokens continuously stream!
    let mut switches_done = 0usize;
    let mut next_switch = tokio::time::interval(Duration::from_millis(25));
    let mut assistant_id = None;
    let mut finished = false;

    tokio::time::timeout(Duration::from_secs(8), async {
        while !finished {
            tokio::select! {
                _ = next_switch.tick(), if switches_done < 8 => {
                    let target = if switches_done.is_multiple_of(2) { conv_b_id } else { conv_a_id };
                    handle
                        .send(AppCommand::SelectConversation { conversation_id: target })
                        .expect("rapid switch");
                    switches_done += 1;
                }
                maybe_ev = rx.recv() => {
                    let ev = maybe_ev.expect("channel closed");
                    if let CoreEvent::StreamFinished {
                        conversation_id,
                        message_id,
                        status,
                        ..
                    } = &ev && *conversation_id == conv_a_id {
                        assert_eq!(*status, MessageStatus::Complete);
                        assistant_id = Some(*message_id);
                        finished = true;
                    }
                    ui.apply_core_event(ev);
                }
            }
        }
    })
    .await
    .expect("stream did not finish in time");

    // Ensure final active conversation is A.
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_a_id,
        })
        .expect("select A final");
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let matched = matches!(
            &ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_a_id
        );
        ui.apply_core_event(ev);
        matched.then_some(())
    })
    .await;

    let expected: String = expected_response_tokens(&model, 48, DEFAULT_SEED).concat();
    let msg_id = assistant_id.expect("assistant id");
    let rendered = ui
        .active_tree
        .as_ref()
        .and_then(|t| t.get(msg_id))
        .expect("rendered message");
    assert_eq!(
        rendered.content, expected,
        "rapid mid-stream switching must drop 0 tokens and duplicate 0 tokens"
    );
    assert_eq!(rendered.status, MessageStatus::Complete);

    handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn rapid_select_conversation_enforces_latest_selection_wins() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));

    let mut ids: Vec<ConversationId> = Vec::new();
    for i in 0..8 {
        let conv = Conversation::new(format!("Select Target {i}"));
        let cid = conv.id;
        store.create_conversation(&conv).expect("create conv");
        store
            .insert_message(&Message::user(cid, None, format!("Message in {i}")))
            .expect("insert msg");
        ids.push(cid);
    }

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    // Wait for full bootstrap including its initial auto-selected ConversationLoaded
    // (for the most recently updated conversation) so that bootstrap's load cannot
    // race with or be misread as the final rapid SelectConversation below.
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    let mut initial_loaded: Option<ConversationId> = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost && initial_loaded.is_some()) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                CoreEvent::ConversationLoaded { tree } => {
                    initial_loaded = Some(tree.conversation().id);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not emit initial ConversationLoaded in time");

    // Ensure the final target differs from bootstrap's initially loaded conversation.
    if ids.last().copied() == initial_loaded {
        ids.reverse();
    }

    // Fire all 8 selections back-to-back without awaiting.
    for &cid in &ids {
        handle
            .send(AppCommand::SelectConversation {
                conversation_id: cid,
            })
            .expect("select");
    }

    let expected_last = *ids.last().expect("last id");
    assert_ne!(
        Some(expected_last),
        initial_loaded,
        "final selection target should differ from bootstrap auto-selection"
    );
    let mut ui = ShaleUiState::default();
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let matched = matches!(
            &ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == expected_last
        );
        ui.apply_core_event(ev);
        matched.then_some(())
    })
    .await;

    // Drain briefly to verify NO older selection arrives AFTER the latest selection!
    let grace = tokio::time::sleep(Duration::from_millis(100));
    tokio::pin!(grace);
    loop {
        tokio::select! {
            _ = &mut grace => break,
            maybe_ev = rx.recv() => {
                let Some(ev) = maybe_ev else { break };
                if let CoreEvent::ConversationLoaded { ref tree } = ev {
                    panic!(
                        "stale ConversationLoaded({}) arrived AFTER latest selection ({expected_last})",
                        tree.conversation().id
                    );
                }
                ui.apply_core_event(ev);
            }
        }
    }

    assert_eq!(
        ui.active_tree.as_ref().map(|t| t.conversation().id),
        Some(expected_last)
    );

    handle.shutdown();
}

/// Opening a search hit on an abandoned branch (#471) activates that branch, while the reply
/// streaming on the previously active branch runs to completion.
#[tokio::test]
async fn reveal_message_on_inactive_branch_keeps_the_live_stream_running() {
    let gate = Arc::new(Notify::new());
    let (base_url, _reqs, server_task) = spawn_gated_sse_server(vec![ScriptedResponse {
        steps: vec![
            SseStep::Delta {
                text: "Alpha ",
                reasoning: None,
            },
            SseStep::WaitGate(Arc::clone(&gate)),
            SseStep::Delta {
                text: "Omega",
                reasoning: None,
            },
        ],
    }])
    .await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    // The original question and its answer were abandoned by an edit, which is now active.
    let mut conv = Conversation::new("Edited thread");
    let conv_id = conv.id;
    let original = Message::user(conv_id, None, "original wording");
    let original_reply = Message::assistant(
        conv_id,
        Some(original.id),
        ProviderKind::OpenAiCompatible,
        "gpt-4.1",
        "original answer",
        MessageStatus::Complete,
    );
    let edited = Message::user(conv_id, None, "edited wording");
    conv.active_leaf = Some(edited.id);
    let (original_id, original_reply_id) = (original.id, original_reply.id);
    let tree =
        shale_core::ConversationTree::from_messages(conv, vec![original, original_reply, edited])
            .expect("valid tree");
    store.save_tree(&tree).expect("save tree");

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "follow up".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send message");
    let streaming_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamDelta { message_id, .. } => Some(message_id),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::RevealMessage {
            conversation_id: conv_id,
            message_id: original_id,
        })
        .expect("reveal message");
    let revealed = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(tree),
        CoreEvent::StreamFinished { status, .. } => {
            panic!("revealing a message must not end the stream (status={status:?})")
        }
        _ => None,
    })
    .await;
    assert_eq!(
        revealed.conversation().active_leaf,
        Some(original_reply_id),
        "the branch containing the hit must become active"
    );
    let live = revealed.get(streaming_id).expect("streaming message");
    assert_eq!(live.status, MessageStatus::Streaming);
    assert_eq!(live.content, "Alpha ");

    gate.notify_one();
    let status = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            message_id, status, ..
        } if message_id == streaming_id => Some(status),
        _ => None,
    })
    .await;
    assert_eq!(status, MessageStatus::Complete);

    // Both the finished reply and the revealed branch survive, in SQLite and in the tree cache.
    let stored = store.load_tree(conv_id).expect("load tree");
    assert_eq!(stored.conversation().active_leaf, Some(original_reply_id));
    assert_eq!(
        stored.get(streaming_id).expect("stored reply").content,
        "Alpha Omega"
    );
    // Revealing a message that is already on the active path leaves the leaf alone.
    handle
        .send(AppCommand::RevealMessage {
            conversation_id: conv_id,
            message_id: original_id,
        })
        .expect("reveal message again");
    let cached = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(cached.conversation().active_leaf, Some(original_reply_id));
    let reply = cached.get(streaming_id).expect("cached reply");
    assert_eq!(reply.content, "Alpha Omega");
    assert_eq!(reply.status, MessageStatus::Complete);

    server_task.abort();
}

/// Every command that supersedes a selection within its own window, aimed at `other`.
fn selection_superseding_commands(
    other: ConversationId,
    user_id: MessageId,
    assistant_id: MessageId,
) -> Vec<(&'static str, AppCommand)> {
    let model_id = "gpt-4.1".to_owned();
    vec![
        (
            // Also what a lagging window sends to resync itself.
            "SelectConversation",
            AppCommand::SelectConversation {
                conversation_id: other,
            },
        ),
        (
            "CreateConversation",
            AppCommand::CreateConversation {
                title: Some("Created by B".into()),
                folder_id: None,
                preset_id: None,
                request_id: None,
            },
        ),
        (
            "EditAndBranch",
            AppCommand::EditAndBranch {
                conversation_id: other,
                target_message_id: user_id,
                new_content: "Edited by B".into(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: model_id.clone(),
                params: ModelParams::default(),
                use_knowledge: false,
                preset_id: shale_core::ActivePreset::None,
            },
        ),
        (
            "Regenerate",
            AppCommand::Regenerate {
                conversation_id: other,
                assistant_message_id: assistant_id,
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: model_id.clone(),
                params: ModelParams::default(),
                use_knowledge: false,
                preset_id: shale_core::ActivePreset::None,
            },
        ),
        (
            "SwitchBranch",
            AppCommand::SwitchBranch {
                conversation_id: other,
                message_id: assistant_id,
                delta: 1,
            },
        ),
        (
            "SelectBranchNode",
            AppCommand::SelectBranchNode {
                conversation_id: other,
                message_id: assistant_id,
            },
        ),
        (
            "RevealMessage",
            AppCommand::RevealMessage {
                conversation_id: other,
                message_id: assistant_id,
            },
        ),
        (
            "ForkConversation",
            AppCommand::ForkConversation {
                conversation_id: other,
                pivot_message_id: assistant_id,
                new_title: None,
            },
        ),
        (
            "PromoteQuickAsk",
            AppCommand::PromoteQuickAsk {
                model_chosen: false,
                pricing: None,
                provider_id: None,
                window_id: WindowId::new(),
                conversation_id: None,
                prompt: "Asked by B".into(),
                response: "Answer".into(),
                reasoning: None,
                response_status: None,
                unsent_draft: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id,
                params: ModelParams::default(),
                usage: None,
                latency: None,
                preset_id: shale_core::ActivePreset::None,
            },
        ),
    ]
}

#[tokio::test]
async fn select_conversation_survives_superseding_commands_from_another_window() {
    // A local mock keeps EditAndBranch and Regenerate off the network.
    let (base_url, _reqs, server_task) = spawn_gated_sse_server(Vec::new()).await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));

    let target = Conversation::new("Window A target");
    let target_id = target.id;
    store.create_conversation(&target).expect("create target");
    let other = Conversation::new("Window B thread");
    let other_id = other.id;
    store.create_conversation(&other).expect("create other");
    let user = Message::user(other_id, None, "Question");
    store.insert_message(&user).expect("insert user");
    let assistant = Message::assistant(
        other_id,
        Some(user.id),
        ProviderKind::OpenAiCompatible,
        "gpt-4.1",
        "Answer",
        MessageStatus::Complete,
    );
    store.insert_message(&assistant).expect("insert assistant");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        // Quick Ask mode skips the automatic initial load, so every load of the
        // target below was requested by window A.
        EngineConfig {
            quick_ask_mode: true,
            ..test_engine_config(Duration::from_secs(60))
        },
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    let commands = handle.command_sender();
    let secondary = WindowId::new();
    for window_a_is_primary in [true, false] {
        for (name, command) in selection_superseding_commands(other_id, user.id, assistant.id) {
            assert!(command.supersedes_selection(), "{name}");
            let select = AppCommand::SelectConversation {
                conversation_id: target_id,
            };
            if window_a_is_primary {
                commands.send(select).expect("select from A");
                commands
                    .send_from_window(secondary, command)
                    .expect("command from B");
            } else {
                commands
                    .send_from_window(secondary, select)
                    .expect("select from A");
                commands.send(command).expect("command from B");
            }

            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let event = rx.recv().await.expect("engine event channel closed");
                    if matches!(
                        &event,
                        CoreEvent::ConversationLoaded { tree }
                            if tree.conversation().id == target_id
                    ) {
                        break;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "{name} in window B dropped window A's load (A primary: {window_a_is_primary})"
                )
            });
        }
    }

    handle.shutdown();
    server_task.abort();
}

#[tokio::test]
async fn newer_selection_in_the_same_secondary_window_still_supersedes_older_ones() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let ids: Vec<ConversationId> = (0..8)
        .map(|i| {
            let conv = Conversation::new(format!("Target {i}"));
            store.create_conversation(&conv).expect("create conv");
            conv.id
        })
        .collect();
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        EngineConfig {
            quick_ask_mode: true,
            ..test_engine_config(Duration::from_secs(60))
        },
    );
    wait_bootstrap(&mut rx).await;

    let commands = handle.command_sender();
    let window = WindowId::new();
    for &conversation_id in &ids {
        commands
            .send_from_window(window, AppCommand::SelectConversation { conversation_id })
            .expect("select");
    }

    let last = *ids.last().expect("last id");
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == last
        )
        .then_some(())
    })
    .await;
    let late_load = tokio::time::timeout(Duration::from_millis(100), async {
        loop {
            match rx.recv().await {
                Some(CoreEvent::ConversationLoaded { tree }) => break tree.conversation().id,
                Some(_) => {}
                None => std::future::pending().await,
            }
        }
    })
    .await;
    assert!(
        late_load.is_err(),
        "stale load {late_load:?} arrived after the newest selection"
    );

    handle.shutdown();
}

#[tokio::test]
async fn secondary_window_selection_does_not_cancel_primary_bootstrap_load() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let newest = Conversation::new("Newest");
    let newest_id = newest.id;
    store.create_conversation(&newest).expect("create newest");
    // Clearly older, so bootstrap always picks `newest` as the initial tree.
    let mut older = Conversation::new("Older");
    older.updated_at -= chrono::Duration::hours(1);
    store.create_conversation(&older).expect("create older");
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    // The single-threaded test runtime has not polled the engine yet, so this
    // command is dispatched while bootstrap is still running.
    handle
        .command_sender()
        .send_from_window(
            WindowId::new(),
            AppCommand::SelectConversation {
                conversation_id: older.id,
            },
        )
        .expect("select from secondary window");

    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == newest_id
        )
        .then_some(())
    })
    .await;

    handle.shutdown();
}
