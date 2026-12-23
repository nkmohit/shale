use super::*;

#[tokio::test]
async fn concurrent_send_edit_and_regenerate_drain_superseded_stream_first_but_switch_branch_keeps_it()
 {
    let gate_1 = Arc::new(Notify::new());
    let gate_2 = Arc::new(Notify::new());
    let gate_3 = Arc::new(Notify::new());
    let gate_4 = Arc::new(Notify::new());

    let scripts = vec![
        // Stream 1: will be superseded by SendMessage
        ScriptedResponse {
            steps: vec![
                SseStep::Delta {
                    text: "Stream1-Partial",
                    reasoning: None,
                },
                SseStep::WaitGate(Arc::clone(&gate_1)),
                SseStep::Delta {
                    text: "ShouldNotArrive1",
                    reasoning: None,
                },
            ],
        },
        // Stream 2 (from second SendMessage): will be superseded by EditAndBranch
        ScriptedResponse {
            steps: vec![
                SseStep::Delta {
                    text: "Stream2-Partial",
                    reasoning: None,
                },
                SseStep::WaitGate(Arc::clone(&gate_2)),
                SseStep::Delta {
                    text: "ShouldNotArrive2",
                    reasoning: None,
                },
            ],
        },
        // Stream 3 (from EditAndBranch): will be superseded by Regenerate
        ScriptedResponse {
            steps: vec![
                SseStep::Delta {
                    text: "Stream3-Partial",
                    reasoning: None,
                },
                SseStep::WaitGate(Arc::clone(&gate_3)),
                SseStep::Delta {
                    text: "ShouldNotArrive3",
                    reasoning: None,
                },
            ],
        },
        // Stream 4 (from Regenerate): keeps running across SwitchBranch
        ScriptedResponse {
            steps: vec![
                SseStep::Delta {
                    text: "Stream4-Partial",
                    reasoning: None,
                },
                SseStep::WaitGate(Arc::clone(&gate_4)),
                SseStep::Delta {
                    text: " and Stream4-Rest",
                    reasoning: None,
                },
            ],
        },
    ];

    let (base_url, recorded_reqs, server_task) = spawn_gated_sse_server(scripts).await;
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

    let conv = Conversation::new("Race Guard Conv");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");

    // 1. Start Stream 1
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "First prompt".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send 1");

    let mut u1_id = None;
    let m1_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::MessageAdded {
            conversation_id,
            message,
        } if conversation_id == conv_id && message.role == shale_core::Role::User => {
            u1_id = Some(message.id);
            None
        }
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            ..
        } if conversation_id == conv_id && text_delta.contains("Stream1-Partial") => {
            Some(message_id)
        }
        _ => None,
    })
    .await;
    let u1_id = u1_id.expect("u1_id");

    // 2. While Stream 1 is active, send a second SendMessage!
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Second prompt while first is streaming".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send 2");

    let mut saw_m1_cancelled = false;
    let m2_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Cancelled,
            ..
        } if conversation_id == conv_id && message_id == m1_id => {
            saw_m1_cancelled = true;
            None
        }
        CoreEvent::MessageAdded {
            conversation_id,
            message,
        } if conversation_id == conv_id && message.role == shale_core::Role::User => {
            assert!(
                saw_m1_cancelled,
                "Stream 1 must finish cancelling BEFORE SendMessage inserts the new user message"
            );
            None
        }
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            ..
        } if conversation_id == conv_id
            && message_id != m1_id
            && text_delta.contains("Stream2-Partial") =>
        {
            Some(message_id)
        }
        _ => None,
    })
    .await;

    let m1_db = store.get_message(m1_id).expect("m1 in SQLite");
    assert_eq!(m1_db.status, MessageStatus::Cancelled);
    assert_eq!(m1_db.content, "Stream1-Partial");
    // Verify second request saw Stream1-Partial in history cleanly.
    {
        let reqs = recorded_reqs.lock().expect("reqs");
        assert!(reqs.len() >= 2, "expected at least 2 requests");
        let second_msgs = reqs[1]["messages"].as_array().expect("messages array");
        assert!(
            second_msgs.iter().any(|m| {
                m["role"] == "assistant"
                    && m["content"]
                        .as_str()
                        .is_some_and(|c| c.contains("Stream1-Partial"))
            }),
            "prompt history should include flushed cancelled assistant turn"
        );
    }

    // 3. While Stream 2 is active, send EditAndBranch on u1_id!
    handle
        .send(AppCommand::EditAndBranch {
            conversation_id: conv_id,
            target_message_id: u1_id,
            new_content: "Edited Branch B prompt".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("edit and branch");

    let mut saw_m2_cancelled = false;
    let mut saw_branch_b_loaded = false;
    let m3_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Cancelled,
            ..
        } if conversation_id == conv_id && message_id == m2_id => {
            assert!(
                !saw_branch_b_loaded,
                "stale StreamFinished for m2 must NEVER arrive after new branch ConversationLoaded"
            );
            saw_m2_cancelled = true;
            None
        }
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => {
            assert!(
                saw_m2_cancelled,
                "m2 must finish cancelling BEFORE EditAndBranch loads the new branch"
            );
            saw_branch_b_loaded = true;
            None
        }
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            ..
        } if conversation_id == conv_id
            && message_id != m2_id
            && text_delta.contains("Stream3-Partial") =>
        {
            Some(message_id)
        }
        _ => None,
    })
    .await;
    assert_eq!(
        store.get_message(m2_id).expect("m2 in DB").status,
        MessageStatus::Cancelled
    );
    assert_eq!(
        store.get_message(m2_id).expect("m2 in DB").content,
        "Stream2-Partial"
    );

    // 4. While Stream 3 is active, send Regenerate on m3_id!
    handle
        .send(AppCommand::Regenerate {
            conversation_id: conv_id,
            assistant_message_id: m3_id,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("regenerate");

    let mut saw_m3_cancelled = false;
    let mut saw_regen_loaded = false;
    let m4_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Cancelled,
            ..
        } if conversation_id == conv_id && message_id == m3_id => {
            assert!(
                !saw_regen_loaded,
                "stale StreamFinished for m3 must NEVER arrive after Regenerate ConversationLoaded"
            );
            saw_m3_cancelled = true;
            None
        }
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => {
            assert!(
                saw_m3_cancelled,
                "m3 must finish cancelling BEFORE Regenerate loads the sibling branch"
            );
            saw_regen_loaded = true;
            None
        }
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            ..
        } if conversation_id == conv_id
            && message_id != m3_id
            && text_delta.contains("Stream4-Partial") =>
        {
            Some(message_id)
        }
        _ => None,
    })
    .await;
    assert_eq!(
        store.get_message(m3_id).expect("m3 in DB").status,
        MessageStatus::Cancelled
    );
    assert_eq!(
        store.get_message(m3_id).expect("m3 in DB").content,
        "Stream3-Partial"
    );

    // 5. While Stream 4 is active, SwitchBranch back to m3_id's sibling. Viewing another branch
    // must not cancel the stream (#463).
    handle
        .send(AppCommand::SwitchBranch {
            conversation_id: conv_id,
            message_id: m4_id,
            delta: -1,
        })
        .expect("switch branch");

    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            message_id, status, ..
        } if message_id == m4_id => {
            panic!("SwitchBranch must not end the stream, got {status:?}")
        }
        CoreEvent::ConversationLoaded { tree }
            if tree.conversation().id == conv_id
                && tree.conversation().active_leaf == Some(m3_id) =>
        {
            let live = tree.get(m4_id).expect("m4 in switched tree");
            assert_eq!(live.status, MessageStatus::Streaming);
            assert_eq!(live.content, "Stream4-Partial");
            Some(())
        }
        _ => None,
    })
    .await;

    gate_4.notify_one();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            message_id, status, ..
        } if message_id == m4_id => {
            assert_eq!(status, MessageStatus::Complete);
            Some(())
        }
        _ => None,
    })
    .await;

    let m4_db = store.get_message(m4_id).expect("m4 in DB");
    assert_eq!(m4_db.status, MessageStatus::Complete);
    assert_eq!(m4_db.content, "Stream4-Partial and Stream4-Rest");
    assert_eq!(
        store
            .get_conversation(conv_id)
            .expect("conversation in DB")
            .active_leaf,
        Some(m3_id),
        "a finishing stream must not move the user's chosen branch"
    );

    // 6. Selecting m4 in the branch map shows the completed reply from the cached tree.
    handle
        .send(AppCommand::SelectBranchNode {
            conversation_id: conv_id,
            message_id: m4_id,
        })
        .expect("select branch node");
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree }
            if tree.conversation().id == conv_id
                && tree.conversation().active_leaf == Some(m4_id) =>
        {
            let done = tree.get(m4_id).expect("m4 in selected tree");
            assert_eq!(done.status, MessageStatus::Complete);
            assert_eq!(done.content, "Stream4-Partial and Stream4-Rest");
            Some(())
        }
        _ => None,
    })
    .await;

    handle.shutdown();
    server_task.abort();
}

#[tokio::test]
async fn delete_conversation_mid_stream_drains_and_suppresses_post_delete_events() {
    let gate = Arc::new(Notify::new());
    let scripts = vec![ScriptedResponse {
        steps: vec![
            SseStep::Delta {
                text: "Streaming before delete...",
                reasoning: None,
            },
            SseStep::WaitGate(Arc::clone(&gate)),
            SseStep::Delta {
                text: "Must never appear",
                reasoning: None,
            },
        ],
    }];

    let (base_url, _reqs, server_task) = spawn_gated_sse_server(scripts).await;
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

    let conv = Conversation::new("Delete Mid-Stream");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Start streaming then delete me".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send");

    // Wait until first delta arrives so stream is actively running.
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamDelta {
            conversation_id,
            text_delta,
            ..
        } if conversation_id == conv_id && text_delta.contains("Streaming before delete") => {
            Some(())
        }
        _ => None,
    })
    .await;

    // Delete conversation mid-stream!
    handle
        .send(AppCommand::DeleteConversation {
            conversation_id: conv_id,
        })
        .expect("delete");

    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationDeleted { conversation_id } if conversation_id == conv_id => {
            Some(())
        }
        CoreEvent::StreamFinished {
            conversation_id, ..
        } if conversation_id == conv_id => {
            panic!("DeleteConversation must suppress StreamFinished for the deleted conversation");
        }
        _ => None,
    })
    .await;

    // Release server gate and observe events for 200 ms: ZERO post-delete events for conv_id.
    gate.notify_waiters();
    let mut cost_events_after_delete = 0usize;
    let deadline = tokio::time::sleep(Duration::from_millis(200));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            maybe_ev = rx.recv() => {
                let Some(ev) = maybe_ev else { break };
                match ev {
                    CoreEvent::StreamDelta { conversation_id, .. }
                    | CoreEvent::StreamFinished { conversation_id, .. }
                    | CoreEvent::StreamError { conversation_id, .. }
                    | CoreEvent::ToolCallUpdated { conversation_id, .. }
                    | CoreEvent::ToolApprovalRequested { conversation_id, .. }
                        if conversation_id == conv_id =>
                    {
                        panic!("unexpected post-deletion stream event for deleted conversation: {ev:?}");
                    }
                    CoreEvent::Notification { level: NotificationLevel::Error, title, message } => {
                        panic!("unexpected error notification after DeleteConversation ({title}): {message}");
                    }
                    CoreEvent::CostSummaryUpdated { .. } => {
                        cost_events_after_delete += 1;
                    }
                    _ => {}
                }
            }
        }
    }

    // At most 1 CostSummaryUpdated from DeleteConversation itself (never a second from dying stream).
    assert!(
        cost_events_after_delete <= 1,
        "expected at most 1 CostSummaryUpdated from delete, got {cost_events_after_delete}"
    );
    assert!(
        !store.conversation_exists(conv_id).expect("exists check"),
        "deleted conversation must be removed from SQLite"
    );

    handle.shutdown();
    server_task.abort();
}
