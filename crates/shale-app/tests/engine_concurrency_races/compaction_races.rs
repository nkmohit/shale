use super::*;

fn seed_long_conversation(
    store: &Store,
    title: &str,
    turns: usize,
) -> (
    ConversationId,
    Vec<(shale_core::MessageId, shale_core::MessageId)>,
    shale_core::MessageId,
) {
    let conv = Conversation::new(title);
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");

    let mut parent = None;
    let mut pairs = Vec::with_capacity(turns);
    for i in 0..turns {
        let user = Message::user(
            conv_id,
            parent,
            format!(
                "OLD_USER_SENTINEL_{i}: Detailed architecture question for turn {i}. {}",
                "historical context detail ".repeat(20)
            ),
        );
        store.insert_message(&user).expect("insert user");

        let assistant = Message::assistant(
            conv_id,
            Some(user.id),
            ProviderKind::OpenAiCompatible,
            "gpt-4.1",
            format!(
                "OLD_ASST_SENTINEL_{i}: Thorough engineering answer for turn {i}. {}",
                "historical rationale detail ".repeat(20)
            ),
            MessageStatus::Complete,
        );
        store.insert_message(&assistant).expect("insert assistant");
        pairs.push((user.id, assistant.id));
        parent = Some(assistant.id);
    }
    let leaf_a = parent.expect("at least one turn");
    store
        .set_active_leaf(conv_id, Some(leaf_a))
        .expect("set active leaf");
    (conv_id, pairs, leaf_a)
}

async fn flush_command_queue_barrier(
    handle: &EngineHandle,
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    query: &str,
) {
    handle
        .send(AppCommand::SearchConversations {
            query: query.to_owned(),
            limit: 1,
        })
        .expect("send barrier SearchConversations");
    recv_until(rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::SearchResults { query: q, .. } if q == query => Some(()),
        _ => None,
    })
    .await;
}

/// Regression test for issue #340 (engine-level stale-leaf snapshot case):
/// Opening a long conversation ending at message A, starting `CompactBranch` with a
/// delayed mock summary response, and submitting a follow-up that carries the stale
/// pre-compaction leaf `Some(A)` before compaction finishes must attach the follow-up
/// to the new summary root, exclude original turns from the provider request, and
/// persist the compacted path across SQLite reload and conversation reopen.
#[tokio::test]
async fn send_with_stale_leaf_during_compaction_attaches_to_summary_and_excludes_old_history() {
    let summary_started = Arc::new(Notify::new());
    let release_summary = Arc::new(Notify::new());

    let scripts = vec![
        // Request 1: delayed branch compaction summary completion.
        ScriptedResponse {
            steps: vec![
                SseStep::Signal(Arc::clone(&summary_started)),
                SseStep::WaitGate(Arc::clone(&release_summary)),
                SseStep::Delta {
                    text: "COMPACTED_SUMMARY_MARKER: Concise summary of earlier turns.",
                    reasoning: None,
                },
            ],
        },
        // Request 2: follow-up turn after compaction completes.
        ScriptedResponse {
            steps: vec![SseStep::Delta {
                text: "FOLLOWUP_REPLY_ON_COMPACTED_BRANCH",
                reasoning: None,
            }],
        },
    ];

    let (base_url, recorded_reqs, server_task) = spawn_gated_sse_server(scripts).await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let (conv_id, pairs, leaf_a) = seed_long_conversation(&store, "Compaction Race Stale Leaf", 4);

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    // Open the conversation so the engine caches the pre-compaction tree ending at leaf A.
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_id,
        })
        .expect("select conv");
    let loaded = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(loaded.conversation().active_leaf, Some(leaf_a));

    // Start CompactBranch with a delayed mock summary response.
    let wait_summary_started = summary_started.notified();
    tokio::pin!(wait_summary_started);
    wait_summary_started.as_mut().enable();

    handle
        .send(AppCommand::CompactBranch {
            conversation_id: conv_id,
            pivot_message_id: Some(leaf_a),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
        })
        .expect("send CompactBranch");

    tokio::time::timeout(Duration::from_secs(3), wait_summary_started)
        .await
        .expect("compaction summary HTTP request should start");

    // Submit a follow-up BEFORE the summary arrives, carrying the stale pre-compaction leaf A.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: Some(leaf_a),
            content: "FOLLOWUP_PROMPT_AFTER_COMPACT".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send follow-up during compaction");

    // Ensure run_engine_loop has dispatched and queued SendMessage while compaction is still blocked.
    flush_command_queue_barrier(&handle, &mut rx, "compaction-race-stale-leaf-barrier").await;

    // Release the delayed mock summary response.
    release_summary.notify_one();

    let mut summary_message_id = None;
    let mut followup_user_msg = None;
    let followup_assistant_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::BranchCompacted {
            conversation_id,
            summary_message_id: sid,
            ..
        } if conversation_id == conv_id => {
            summary_message_id = Some(sid);
            None
        }
        CoreEvent::MessageAdded {
            conversation_id,
            message,
        } if conversation_id == conv_id
            && message.role == shale_core::Role::User
            && message.content == "FOLLOWUP_PROMPT_AFTER_COMPACT" =>
        {
            followup_user_msg = Some(*message);
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        CoreEvent::BranchCompactionFailed { reason, .. } => {
            panic!("unexpected compaction failure: {reason}")
        }
        _ => None,
    })
    .await;

    let summary_id = summary_message_id.expect("expected BranchCompacted event");
    let followup_user = followup_user_msg.expect("expected follow-up user MessageAdded");

    // 1. Follow-up must descend from the newly created summary node, NOT leaf A.
    assert_eq!(
        followup_user.parent_id,
        Some(summary_id),
        "follow-up sent during compaction must attach to summary root, not pre-compaction leaf A"
    );

    // 2. Subsequent provider request must contain the summary + follow-up and exclude all original turns.
    {
        let reqs = recorded_reqs.lock().expect("lock recorded requests");
        assert_eq!(
            reqs.len(),
            2,
            "expected exactly 2 provider requests (compaction summary + follow-up)"
        );
        let followup_req_json =
            serde_json::to_string(&reqs[1]).expect("serialize follow-up request");
        assert!(
            followup_req_json.contains("COMPACTED_SUMMARY_MARKER"),
            "follow-up provider request must include compacted summary, got: {followup_req_json}"
        );
        assert!(
            followup_req_json.contains("FOLLOWUP_PROMPT_AFTER_COMPACT"),
            "follow-up provider request must include follow-up prompt"
        );
        for i in 0..pairs.len() {
            assert!(
                !followup_req_json.contains(&format!("OLD_USER_SENTINEL_{i}")),
                "follow-up provider request must exclude original user turn {i}, got: {followup_req_json}"
            );
            assert!(
                !followup_req_json.contains(&format!("OLD_ASST_SENTINEL_{i}")),
                "follow-up provider request must exclude original assistant turn {i}, got: {followup_req_json}"
            );
        }
    }

    // 3. Reloading directly from SQLite and reopening via SelectConversation must show the compacted path.
    let reloaded = store.load_tree(conv_id).expect("reload tree from SQLite");
    assert_eq!(
        reloaded.conversation().active_leaf,
        Some(followup_assistant_id)
    );
    let active_ids: Vec<shale_core::MessageId> = reloaded
        .current_active_path()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(
        active_ids,
        vec![summary_id, followup_user.id, followup_assistant_id],
        "persisted active branch must be [summary, follow-up user, follow-up assistant]"
    );
    assert!(
        reloaded.get(leaf_a).is_some(),
        "original pre-compaction branch must remain preserved in SQLite"
    );

    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_id,
        })
        .expect("reopen conv");
    let reopened = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(tree),
        _ => None,
    })
    .await;
    let reopened_ids: Vec<shale_core::MessageId> = reopened
        .current_active_path()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(
        reopened_ids,
        vec![summary_id, followup_user.id, followup_assistant_id],
        "reopening conversation must display the compacted path"
    );

    handle.shutdown();
    server_task.abort();
}

/// Regression test for issue #340 (ordinary composer follow-up with `parent_id: None`):
/// Submitting an ordinary follow-up (`parent_id: None`) while `CompactBranch` is awaiting
/// a delayed summary resolves against the newly active summary leaf, excludes the original
/// pre-compaction turns from the provider request, and persists the compacted branch.
#[tokio::test]
async fn send_with_none_parent_during_compaction_attaches_to_summary_and_excludes_old_history() {
    let summary_started = Arc::new(Notify::new());
    let release_summary = Arc::new(Notify::new());

    let scripts = vec![
        ScriptedResponse {
            steps: vec![
                SseStep::Signal(Arc::clone(&summary_started)),
                SseStep::WaitGate(Arc::clone(&release_summary)),
                SseStep::Delta {
                    text: "COMPACTED_SUMMARY_NONE_PARENT: Distilled context.",
                    reasoning: None,
                },
            ],
        },
        ScriptedResponse {
            steps: vec![SseStep::Delta {
                text: "FOLLOWUP_REPLY_NONE_PARENT",
                reasoning: None,
            }],
        },
    ];

    let (base_url, recorded_reqs, server_task) = spawn_gated_sse_server(scripts).await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let (conv_id, pairs, leaf_a) = seed_long_conversation(&store, "Compaction Race Active Leaf", 4);

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_id,
        })
        .expect("select conv");
    let _ = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => Some(tree),
        _ => None,
    })
    .await;

    let wait_summary_started = summary_started.notified();
    tokio::pin!(wait_summary_started);
    wait_summary_started.as_mut().enable();

    handle
        .send(AppCommand::CompactBranch {
            conversation_id: conv_id,
            pivot_message_id: Some(leaf_a),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
        })
        .expect("send CompactBranch");

    tokio::time::timeout(Duration::from_secs(3), wait_summary_started)
        .await
        .expect("compaction summary HTTP request should start");

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "ORDINARY_COMPOSER_FOLLOWUP".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send ordinary follow-up");

    flush_command_queue_barrier(&handle, &mut rx, "compaction-race-none-parent-barrier").await;
    release_summary.notify_one();

    let mut summary_message_id = None;
    let mut followup_user_msg = None;
    let followup_assistant_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::BranchCompacted {
            conversation_id,
            summary_message_id: sid,
            ..
        } if conversation_id == conv_id => {
            summary_message_id = Some(sid);
            None
        }
        CoreEvent::MessageAdded {
            conversation_id,
            message,
        } if conversation_id == conv_id
            && message.role == shale_core::Role::User
            && message.content == "ORDINARY_COMPOSER_FOLLOWUP" =>
        {
            followup_user_msg = Some(*message);
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        CoreEvent::BranchCompactionFailed { reason, .. } => {
            panic!("unexpected compaction failure: {reason}")
        }
        _ => None,
    })
    .await;

    let summary_id = summary_message_id.expect("expected BranchCompacted");
    let followup_user = followup_user_msg.expect("expected follow-up user message");
    assert_eq!(followup_user.parent_id, Some(summary_id));

    {
        let reqs = recorded_reqs.lock().expect("lock recorded requests");
        assert_eq!(reqs.len(), 2);
        let followup_req_json =
            serde_json::to_string(&reqs[1]).expect("serialize follow-up request");
        assert!(followup_req_json.contains("COMPACTED_SUMMARY_NONE_PARENT"));
        assert!(followup_req_json.contains("ORDINARY_COMPOSER_FOLLOWUP"));
        for i in 0..pairs.len() {
            assert!(!followup_req_json.contains(&format!("OLD_USER_SENTINEL_{i}")));
            assert!(!followup_req_json.contains(&format!("OLD_ASST_SENTINEL_{i}")));
        }
    }

    let reloaded = store.load_tree(conv_id).expect("reload tree");
    let active_ids: Vec<shale_core::MessageId> = reloaded
        .current_active_path()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(
        active_ids,
        vec![summary_id, followup_user.id, followup_assistant_id]
    );

    handle.shutdown();
    server_task.abort();
}

/// Regression guard for issue #340:
/// Explicit non-leaf branch selections (both replying directly to an older non-leaf node
/// while compaction of the active leaf is in flight, and `EditAndBranch` on an older turn)
/// must still attach to the chosen parent instead of being redirected to the summary root.
#[tokio::test]
async fn explicit_non_leaf_branch_selection_still_attaches_to_chosen_parent() {
    let summary_started = Arc::new(Notify::new());
    let release_summary = Arc::new(Notify::new());

    let scripts = vec![
        // Request 1: delayed compaction summary of leaf A (turn 2 assistant).
        ScriptedResponse {
            steps: vec![
                SseStep::Signal(Arc::clone(&summary_started)),
                SseStep::WaitGate(Arc::clone(&release_summary)),
                SseStep::Delta {
                    text: "COMPACTED_SUMMARY_SHOULD_NOT_CAPTURE_NON_LEAF",
                    reasoning: None,
                },
            ],
        },
        // Request 2: explicit SendMessage branching from older non-leaf node A0.
        ScriptedResponse {
            steps: vec![SseStep::Delta {
                text: "EXPLICIT_NON_LEAF_REPLY",
                reasoning: None,
            }],
        },
        // Request 3: explicit EditAndBranch on older user message U0.
        ScriptedResponse {
            steps: vec![SseStep::Delta {
                text: "EDIT_AND_BRANCH_REPLY",
                reasoning: None,
            }],
        },
    ];

    let (base_url, recorded_reqs, server_task) = spawn_gated_sse_server(scripts).await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let (conv_id, pairs, leaf_a) = seed_long_conversation(&store, "Explicit Non-Leaf Branching", 3);
    let (u0_id, a0_id) = pairs[0];
    assert_ne!(a0_id, leaf_a);

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    let wait_summary_started = summary_started.notified();
    tokio::pin!(wait_summary_started);
    wait_summary_started.as_mut().enable();

    // Start compacting the active leaf (turn 2 assistant).
    handle
        .send(AppCommand::CompactBranch {
            conversation_id: conv_id,
            pivot_message_id: Some(leaf_a),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
        })
        .expect("send CompactBranch");

    tokio::time::timeout(Duration::from_secs(3), wait_summary_started)
        .await
        .expect("compaction summary HTTP request should start");

    // While compaction is in flight, explicitly branch from older non-leaf node a0_id.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: Some(a0_id),
            content: "EXPLICIT_BRANCH_FROM_A0".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send explicit non-leaf branch message");

    flush_command_queue_barrier(&handle, &mut rx, "explicit-non-leaf-barrier").await;
    release_summary.notify_one();

    let mut summary_id = None;
    let mut branch_user_msg = None;
    let branch_asst_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::BranchCompacted {
            conversation_id,
            summary_message_id,
            ..
        } if conversation_id == conv_id => {
            summary_id = Some(summary_message_id);
            None
        }
        CoreEvent::MessageAdded {
            conversation_id,
            message,
        } if conversation_id == conv_id
            && message.role == shale_core::Role::User
            && message.content == "EXPLICIT_BRANCH_FROM_A0" =>
        {
            branch_user_msg = Some(*message);
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    let summary_id = summary_id.expect("expected BranchCompacted");
    let branch_user = branch_user_msg.expect("expected branch user message");
    assert_eq!(
        branch_user.parent_id,
        Some(a0_id),
        "explicit non-leaf parent selection must attach to a0_id, not summary root {summary_id}"
    );

    let reloaded = store.load_tree(conv_id).expect("reload tree");
    let active_ids: Vec<shale_core::MessageId> = reloaded
        .current_active_path()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(
        active_ids,
        vec![u0_id, a0_id, branch_user.id, branch_asst_id],
        "active path must follow explicit non-leaf parent [u0, a0, branch_user, branch_asst]"
    );

    // Also verify provider request for explicit non-leaf branch includes turn 0 and excludes turn 1/2 & summary.
    {
        let reqs = recorded_reqs.lock().expect("lock recorded requests");
        assert_eq!(reqs.len(), 2);
        let req_json = serde_json::to_string(&reqs[1]).expect("serialize branch request");
        assert!(req_json.contains("OLD_USER_SENTINEL_0"));
        assert!(req_json.contains("OLD_ASST_SENTINEL_0"));
        assert!(req_json.contains("EXPLICIT_BRANCH_FROM_A0"));
        assert!(!req_json.contains("OLD_USER_SENTINEL_1"));
        assert!(!req_json.contains("OLD_USER_SENTINEL_2"));
        assert!(!req_json.contains("COMPACTED_SUMMARY_SHOULD_NOT_CAPTURE_NON_LEAF"));
    }

    // Now verify EditAndBranch on older user turn u0_id also attaches cleanly as a sibling of u0_id.
    handle
        .send(AppCommand::EditAndBranch {
            conversation_id: conv_id,
            target_message_id: u0_id,
            new_content: "EDITED_ROOT_U0".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send EditAndBranch");

    let edit_asst_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id && message_id != branch_asst_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    let reloaded_after_edit = store.load_tree(conv_id).expect("reload tree after edit");
    let edit_path = reloaded_after_edit.current_active_path();
    assert_eq!(edit_path.len(), 2);
    assert_eq!(edit_path[0].parent_id, None);
    assert_eq!(edit_path[0].content, "EDITED_ROOT_U0");
    assert_eq!(edit_path[1].id, edit_asst_id);

    handle.shutdown();
    server_task.abort();
}
