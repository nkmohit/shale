//! Branch compaction and title regeneration must not hold the conversation lane during their
//! provider call (#483), and compaction must not run over a streaming reply (#484).

use super::*;

/// Upper bound for a command that must not wait for the provider. The provider timeouts are
/// 12 s and 30 s.
const PROMPT: Duration = Duration::from_secs(1);

struct Fixture {
    handle: EngineHandle,
    rx: shale_app::CoreEventReceiver,
    store: Arc<Store>,
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
    server: tokio::task::JoinHandle<()>,
    conv_id: ConversationId,
    user: Message,
    reply: Message,
    /// A second, inactive branch: one user message at the root.
    other_branch: Message,
}

impl Fixture {
    /// Engine with one finished turn and a second branch, talking to a server that plays `scripts` in order.
    async fn new(scripts: Vec<ScriptedResponse>) -> Self {
        let (base_url, requests, server) = spawn_gated_sse_server(scripts).await;
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));

        let conv = Conversation::new("Original title");
        let conv_id = conv.id;
        store.create_conversation(&conv).expect("create conv");
        let mut parent = None;
        for i in 0..3 {
            let old_user = Message::user(conv_id, parent, format!("OLD_PROMPT_{i}"));
            store.insert_message(&old_user).expect("insert old user");
            let old_reply = Message::assistant(
                conv_id,
                Some(old_user.id),
                ProviderKind::OpenAiCompatible,
                "gpt-4.1",
                format!("OLD_REPLY_{i}"),
                MessageStatus::Complete,
            );
            store.insert_message(&old_reply).expect("insert old reply");
            parent = Some(old_reply.id);
        }
        let user = Message::user(conv_id, parent, "FIRST_PROMPT about sqlite checkpoints");
        store.insert_message(&user).expect("insert user");
        let reply = Message::assistant(
            conv_id,
            Some(user.id),
            ProviderKind::OpenAiCompatible,
            "gpt-4.1",
            "FIRST_REPLY",
            MessageStatus::Complete,
        );
        store.insert_message(&reply).expect("insert reply");
        let other_branch = Message::user(conv_id, None, "OTHER_BRANCH");
        store.insert_message(&other_branch).expect("insert branch");
        store
            .set_active_leaf(conv_id, Some(reply.id))
            .expect("set leaf");

        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            Arc::clone(&store),
            secrets,
            test_engine_config(Duration::from_secs(60)),
        );
        wait_bootstrap(&mut rx).await;
        configure_openai_compat_provider(&handle, &mut rx, base_url).await;
        Self {
            handle,
            rx,
            store,
            requests,
            server,
            conv_id,
            user,
            reply,
            other_branch,
        }
    }

    fn send(&self, cmd: AppCommand) {
        self.handle.send(cmd).expect("send command");
    }

    fn compact(&self) {
        self.send(AppCommand::CompactBranch {
            conversation_id: self.conv_id,
            pivot_message_id: None,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
        });
    }

    fn send_message(&self, content: &str) {
        self.send(AppCommand::SendMessage {
            conversation_id: self.conv_id,
            parent_id: None,
            content: content.into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        });
    }

    fn stop(&self) {
        self.send(AppCommand::StopGeneration {
            conversation_id: self.conv_id,
            message_id: None,
        });
    }

    fn regenerate_title(&self) {
        self.send(AppCommand::RegenerateTitle {
            conversation_id: self.conv_id,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            local_only: false,
        });
    }

    /// Waits until the server has received `count` requests in total.
    async fn wait_for_requests(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.requests.lock().expect("requests").len() < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("provider request should arrive");
    }

    fn request_text(&self, index: usize) -> String {
        self.requests.lock().expect("requests")[index].to_string()
    }

    /// Selects the conversation and returns the loaded tree, which must arrive promptly.
    async fn select_promptly(&mut self) -> Box<shale_core::ConversationTree> {
        let conv_id = self.conv_id;
        self.send(AppCommand::SelectConversation {
            conversation_id: conv_id,
        });
        recv_until(&mut self.rx, PROMPT, |ev| match ev {
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => {
                Some(tree)
            }
            _ => None,
        })
        .await
    }

    async fn wait_compaction_failure(&mut self, timeout: Duration) -> String {
        recv_until(&mut self.rx, timeout, |ev| match ev {
            CoreEvent::BranchCompactionFailed { reason, .. } => Some(reason),
            CoreEvent::BranchCompacted { .. } => panic!("compaction should not succeed"),
            _ => None,
        })
        .await
    }

    async fn wait_compacted(&mut self) -> shale_core::MessageId {
        recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::BranchCompacted {
                summary_message_id, ..
            } => Some(summary_message_id),
            CoreEvent::BranchCompactionFailed { reason, .. } => panic!("failed: {reason}"),
            _ => None,
        })
        .await
    }

    async fn wait_reply_complete(&mut self) -> shale_core::MessageId {
        recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::StreamFinished {
                message_id, status, ..
            } => {
                assert_eq!(status, MessageStatus::Complete);
                Some(message_id)
            }
            CoreEvent::StreamError { error, .. } => panic!("stream error: {error}"),
            _ => None,
        })
        .await
    }

    /// `(role, content)` of the active path in SQLite.
    fn stored_path(&self) -> Vec<(shale_core::Role, String)> {
        self.store
            .load_tree(self.conv_id)
            .expect("load tree")
            .current_active_path()
            .into_iter()
            .map(|m| (m.role, m.content.clone()))
            .collect()
    }

    fn finish(self) {
        self.handle.shutdown();
        self.server.abort();
    }
}

fn answer(text: &'static str) -> ScriptedResponse {
    ScriptedResponse {
        steps: vec![SseStep::Delta {
            text,
            reasoning: None,
        }],
    }
}

/// Answers with `text` once `gate` is notified. An unused gate gives a hung provider.
fn gated_answer(gate: &Arc<Notify>, text: &'static str) -> ScriptedResponse {
    ScriptedResponse {
        steps: vec![
            SseStep::WaitGate(Arc::clone(gate)),
            SseStep::Delta {
                text,
                reasoning: None,
            },
        ],
    }
}

fn hung() -> ScriptedResponse {
    gated_answer(&Arc::new(Notify::new()), "NEVER_SENT")
}

/// The summary would bring the deleted text back.
#[tokio::test]
async fn deleting_a_summarized_message_stops_the_compaction() {
    let gate = Arc::new(Notify::new());
    let mut fx = Fixture::new(vec![gated_answer(&gate, "Summary of FIRST_REPLY")]).await;
    let (conv_id, reply_id) = (fx.conv_id, fx.reply.id);
    fx.compact();
    fx.wait_for_requests(1).await;

    fx.send(AppCommand::DeleteMessage {
        conversation_id: conv_id,
        message_id: reply_id,
    });
    recv_until(&mut fx.rx, PROMPT, |ev| match ev {
        CoreEvent::MessageDeleted { message_id, .. } if message_id == reply_id => Some(()),
        CoreEvent::MessageDeleteFailed { .. } => panic!("the deletion must not be refused"),
        _ => None,
    })
    .await;
    gate.notify_one();

    let reason = fx.wait_compaction_failure(Duration::from_secs(5)).await;
    assert!(reason.contains("deleted"), "{reason}");
    let tree = fx.store.load_tree(conv_id).expect("load tree");
    assert!(
        !tree
            .all_messages()
            .any(|m| m.content.contains("FIRST_REPLY"))
    );
    fx.finish();
}

/// Regression test for #483.
#[tokio::test]
async fn hung_compaction_does_not_block_select_or_delete() {
    let mut fx = Fixture::new(vec![hung(), answer("UNWANTED_REPLY")]).await;
    let conv_id = fx.conv_id;
    fx.compact();
    fx.wait_for_requests(1).await;

    let tree = fx.select_promptly().await;
    assert_eq!(tree.conversation().active_leaf, Some(fx.reply.id));

    // This turn waits for the summary. Deleting the chat must drop it, not run it afterwards.
    fx.send_message("QUEUED_BEFORE_DELETE");
    fx.send(AppCommand::DeleteConversation {
        conversation_id: conv_id,
    });
    let mut compaction_failed = false;
    recv_until(&mut fx.rx, PROMPT, |ev| match ev {
        CoreEvent::BranchCompactionFailed { .. } => {
            compaction_failed = true;
            None
        }
        CoreEvent::ConversationDeleted { conversation_id } if conversation_id == conv_id => {
            Some(())
        }
        _ => None,
    })
    .await;
    assert!(compaction_failed, "the UI must learn that compaction ended");

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        fx.store.load_tree(conv_id).is_err(),
        "the conversation must stay deleted"
    );
    assert_eq!(fx.requests.lock().expect("requests").len(), 1);
    fx.finish();
}

/// Regression test for #483: Stop reaches the compaction, and a turn that was waiting for the
/// summary continues on the original branch.
#[tokio::test]
async fn stop_cancels_compaction_and_releases_the_waiting_turn() {
    let mut fx = Fixture::new(vec![hung(), answer("SECOND_REPLY"), answer("SUMMARY")]).await;
    fx.compact();
    fx.wait_for_requests(1).await;
    fx.send_message("SECOND_PROMPT");
    fx.stop();

    fx.wait_compaction_failure(PROMPT).await;
    fx.wait_reply_complete().await;
    assert_eq!(
        fx.stored_path()
            .into_iter()
            .map(|(_, content)| content)
            .collect::<Vec<_>>(),
        [
            "OLD_PROMPT_0",
            "OLD_REPLY_0",
            "OLD_PROMPT_1",
            "OLD_REPLY_1",
            "OLD_PROMPT_2",
            "OLD_REPLY_2",
            fx.user.content.as_str(),
            "FIRST_REPLY",
            "SECOND_PROMPT",
            "SECOND_REPLY"
        ],
        "a stopped compaction must not leave a summary on the branch"
    );

    // The conversation can be compacted again.
    fx.compact();
    fx.wait_compacted().await;
    fx.finish();
}

/// A turn sent during compaction still starts after it and continues from the summary (#340),
/// although the conversation lane is free in the meantime (#483).
#[tokio::test]
async fn turn_sent_during_compaction_continues_from_the_summary() {
    let release = Arc::new(Notify::new());
    let mut fx = Fixture::new(vec![
        gated_answer(&release, "SUMMARY"),
        answer("SECOND_REPLY"),
    ])
    .await;
    fx.compact();
    fx.wait_for_requests(1).await;
    fx.send_message("SECOND_PROMPT");

    let tree = fx.select_promptly().await;
    assert_eq!(tree.len(), 9, "the turn must wait for the summary");

    release.notify_one();
    fx.wait_compacted().await;
    fx.wait_reply_complete().await;
    assert_eq!(
        fx.stored_path(),
        [
            (shale_core::Role::System, "SUMMARY".to_owned()),
            (shale_core::Role::User, "OLD_PROMPT_1".to_owned()),
            (shale_core::Role::Assistant, "OLD_REPLY_1".to_owned()),
            (shale_core::Role::User, "OLD_PROMPT_2".to_owned()),
            (shale_core::Role::Assistant, "OLD_REPLY_2".to_owned()),
            (shale_core::Role::User, fx.user.content.clone()),
            (shale_core::Role::Assistant, "FIRST_REPLY".to_owned()),
            (shale_core::Role::User, "SECOND_PROMPT".to_owned()),
            (shale_core::Role::Assistant, "SECOND_REPLY".to_owned()),
        ]
    );
    assert!(!fx.request_text(1).contains("OLD_PROMPT_0"));
    assert!(fx.request_text(1).contains("FIRST_REPLY"));
    fx.finish();
}

/// A branch opened during compaction is newer than the compaction, so it stays open.
#[tokio::test]
async fn branch_opened_during_compaction_stays_active() {
    let release = Arc::new(Notify::new());
    let mut fx = Fixture::new(vec![gated_answer(&release, "SUMMARY")]).await;
    let other_id = fx.other_branch.id;
    fx.compact();
    fx.wait_for_requests(1).await;
    fx.send(AppCommand::SelectBranchNode {
        conversation_id: fx.conv_id,
        message_id: other_id,
    });
    recv_until(&mut fx.rx, PROMPT, |ev| match ev {
        CoreEvent::ConversationLoaded { tree }
            if tree.conversation().active_leaf == Some(other_id) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    release.notify_one();
    // `MessageAdded` would open the summary in the UI and scroll the chat to its end.
    let announced_id = recv_until(&mut fx.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::InactiveMessageAdded { message, .. } => Some(message.id),
        CoreEvent::MessageAdded { .. } => panic!("the summary must not be opened"),
        _ => None,
    })
    .await;
    let summary_id = fx.wait_compacted().await;
    assert_eq!(announced_id, summary_id);
    let stored = fx.store.load_tree(fx.conv_id).expect("load tree");
    assert_eq!(stored.conversation().active_leaf, Some(other_id));
    assert!(stored.get(summary_id).is_some(), "the summary is kept");
    // The engine's cached tree agrees with SQLite.
    let cached = fx.select_promptly().await;
    assert_eq!(cached.conversation().active_leaf, Some(other_id));
    assert!(cached.get(summary_id).is_some());
    fx.finish();
}

/// Regression test for #484.
#[tokio::test]
async fn compaction_during_a_streaming_reply_is_rejected_and_keeps_the_reply() {
    let release = Arc::new(Notify::new());
    let mut fx = Fixture::new(vec![
        ScriptedResponse {
            steps: vec![
                SseStep::Delta {
                    text: "STREAMING-",
                    reasoning: None,
                },
                SseStep::WaitGate(Arc::clone(&release)),
                SseStep::Delta {
                    text: "DONE",
                    reasoning: None,
                },
            ],
        },
        answer("SUMMARY"),
    ])
    .await;
    fx.send_message("SECOND_PROMPT");
    recv_until(&mut fx.rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::StreamDelta { .. }).then_some(())
    })
    .await;

    fx.compact();
    let reason = fx.wait_compaction_failure(PROMPT).await;
    assert!(
        reason.contains("conversation has a reply in progress"),
        "got: {reason}"
    );

    release.notify_one();
    let reply_id = fx.wait_reply_complete().await;
    let stored = fx.store.load_tree(fx.conv_id).expect("load tree");
    assert_eq!(stored.conversation().active_leaf, Some(reply_id));
    assert_eq!(
        stored.get(reply_id).expect("reply").content,
        "STREAMING-DONE"
    );
    assert_eq!(stored.len(), 11, "no summary was written");

    // Once the reply is finished, compaction keeps the complete reply verbatim while
    // summarizing only the older prefix.
    fx.compact();
    fx.wait_compacted().await;
    assert!(fx.request_text(1).contains("OLD_PROMPT_0"));
    assert!(!fx.request_text(1).contains("STREAMING-DONE"));
    assert!(
        fx.stored_path()
            .into_iter()
            .any(|(_, content)| content == "STREAMING-DONE")
    );
    fx.finish();
}

/// Regression test for #483: a hung title request blocks nothing, and a title typed by the user
/// in the meantime wins.
#[tokio::test]
async fn hung_title_regeneration_yields_to_select_and_manual_rename() {
    let release = Arc::new(Notify::new());
    let mut fx = Fixture::new(vec![gated_answer(&release, "GENERATED")]).await;
    let conv_id = fx.conv_id;
    fx.regenerate_title();
    fx.wait_for_requests(1).await;
    fx.select_promptly().await;

    fx.send(AppCommand::RenameConversation {
        conversation_id: conv_id,
        title: "Typed by user".into(),
    });
    recv_until(&mut fx.rx, PROMPT, |ev| match ev {
        CoreEvent::ConversationUpdated { conversation }
            if conversation.title == "Typed by user" =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    release.notify_one();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let title = fx.store.get_conversation(conv_id).expect("conv").title;
    assert_eq!(title, "Typed by user");
    fx.finish();
}

/// Regression test for #483: Stop cancels a title regeneration without using the fallback title.
#[tokio::test]
async fn stop_cancels_title_regeneration_and_allows_another() {
    let mut fx = Fixture::new(vec![hung(), answer("Generated title")]).await;
    let conv_id = fx.conv_id;
    fx.regenerate_title();
    fx.wait_for_requests(1).await;
    fx.stop();
    recv_until(&mut fx.rx, PROMPT, |ev| match ev {
        CoreEvent::Notification { title, .. } if title == "Title Regeneration Stopped" => Some(()),
        _ => None,
    })
    .await;
    let title = fx.store.get_conversation(conv_id).expect("conv").title;
    assert_eq!(title, "Original title");

    fx.regenerate_title();
    recv_until(&mut fx.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation }
            if conversation.title == "Generated title" =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    fx.finish();
}
