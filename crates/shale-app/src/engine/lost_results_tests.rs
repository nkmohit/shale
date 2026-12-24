//! Results that the engine must not lose silently: finished replies that storage refuses
//! (#703), names given during automatic titling (#700), the usage of finished tool rounds
//! (#710) and failed Local Knowledge searches (#697).

use rusqlite::Connection;
use shale_core::{
    AppPreferences, Conversation, CostSummary, Message, MessageId, MessageStatus, ModelParams,
    ProviderConfig, SecretKey, TokenUsage,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::bootstrap::shutdown_engine;
use super::conversations::{
    handle_delete_message, handle_rename_conversation, handle_select_conversation,
};
use super::knowledge::{
    handle_list_indexed_files, handle_search_knowledge_preview, resolve_knowledge_embedder,
};
use super::resume::{ContinueReplyParams, handle_continue_reply};
use super::tests::test_engine_state;
use super::titles::persist_refined_title;
use super::turns::{SendMessageParams, handle_send_message};
use super::*;

const WAIT: Duration = Duration::from_secs(20);
const REPLY: &str = "The whole answer, including its end.";

/// An engine on a database file, so that a second connection can make storage fail.
struct Fixture {
    state: Arc<EngineState>,
    events: crate::event_channel::CoreEventReceiver,
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let (mut state, events) = test_engine_state();
        let store = Store::open(dir.path().join("test.db"), Arc::clone(&state.secrets))
            .expect("open file store");
        Arc::get_mut(&mut state)
            .expect("state not shared yet")
            .store = Arc::new(store);
        Self { state, events, dir }
    }

    fn sql(&self, sql: &str) {
        Connection::open(self.dir.path().join("test.db"))
            .and_then(|conn| conn.execute_batch(sql))
            .expect("run test SQL");
    }

    /// Refuses the final write of a reply, as a full disk does. Checkpoints still succeed.
    fn refuse_finished_replies(&self) {
        self.sql(
            "CREATE TRIGGER refuse_finished BEFORE UPDATE OF status ON messages
             BEGIN SELECT RAISE(FAIL, 'database or disk is full'); END;",
        );
    }

    fn accept_finished_replies(&self) {
        self.sql("DROP TRIGGER refuse_finished;");
    }

    async fn wait_for<T>(&mut self, mut pick: impl FnMut(&CoreEvent) -> Option<T>) -> T {
        tokio::time::timeout(WAIT, async {
            loop {
                let event = self.events.recv().await.expect("event channel open");
                if let Some(found) = pick(&event) {
                    return found;
                }
            }
        })
        .await
        .expect("expected event in time")
    }

    async fn wait_for_notification(&mut self, expected: &str) -> (NotificationLevel, String) {
        self.wait_for(|event| match event {
            CoreEvent::Notification {
                level,
                title,
                message,
            } if title == expected => Some((*level, message.clone())),
            _ => None,
        })
        .await
    }

    async fn wait_for_save_state(&mut self, expected: bool) -> MessageId {
        self.wait_for(|event| match event {
            CoreEvent::ReplySaveStateChanged {
                message_id, saved, ..
            } if *saved == expected => Some(*message_id),
            _ => None,
        })
        .await
    }

    async fn wait_for_cost_summary(&mut self) -> CostSummary {
        self.wait_for(|event| match event {
            CoreEvent::CostSummaryUpdated { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .await
    }

    /// Sends a first message and returns its conversation.
    async fn send(&self, use_knowledge: bool) -> ConversationId {
        let conversation = Conversation::new("Fixed title");
        let conversation_id = conversation.id;
        self.state
            .store
            .create_conversation(&conversation)
            .expect("create conversation");
        handle_send_message(
            &self.state,
            SendMessageParams {
                send_id: 0,
                conversation_id,
                parent_id: None,
                content: "zebra".into(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: "gpt-4o".into(),
                params: ModelParams::default(),
                use_knowledge,
                tool_scope: self
                    .state
                    .request_tool_scope(shale_core::ActivePreset::None),
            },
        )
        .await;
        conversation_id
    }

    /// Answers one chat request after the other with these HTTP statuses and bodies.
    async fn script_provider(&self, responses: Vec<(&'static str, String)>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock provider");
        let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        config.base_url = format!("http://{}/v1", listener.local_addr().expect("address"));
        config.enabled = true;
        self.state
            .store
            .upsert_provider_config(&config)
            .expect("save provider");
        self.state
            .secrets
            .set(&config.keychain_account, &SecretKey::new("test-key"))
            .expect("save test key");
        tokio::spawn(async move {
            for (status, body) in responses {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut received = Vec::new();
                let mut chunk = [0_u8; 4096];
                loop {
                    let read = socket.read(&mut chunk).await.expect("read request");
                    received.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&received);
                    let complete = text.split_once("\r\n\r\n").is_some_and(|(_, body)| {
                        serde_json::from_str::<serde_json::Value>(body).is_ok()
                    });
                    if complete || read == 0 {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
            }
        });
    }
}

fn sse(chunks: &[serde_json::Value]) -> String {
    let mut body: String = chunks
        .iter()
        .map(|chunk| format!("data: {chunk}\n\n"))
        .collect();
    body.push_str("data: [DONE]\n\n");
    body
}

fn usage_chunk(input: u64, output: u64) -> serde_json::Value {
    serde_json::json!({
        "choices": [],
        "usage": {
            "prompt_tokens": input,
            "completion_tokens": output,
            "total_tokens": input + output,
        },
    })
}

fn complete_reply() -> (&'static str, String) {
    let body = sse(&[
        serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": REPLY}, "finish_reason": "stop"}],
        }),
        usage_chunk(100, 10),
    ]);
    ("200 OK", body)
}

fn assert_whole_reply(message: Option<&Message>) {
    let message = message.expect("reply present");
    assert_eq!(message.content, REPLY);
    assert_eq!(message.status, MessageStatus::Complete);
    assert_eq!(message.usage.map(|usage| usage.input_tokens), Some(100));
}

#[test]
fn unsaved_replies_are_retried_with_growing_pauses() {
    let pauses: Vec<u64> = std::iter::successors(Some(Duration::from_secs(1)), |pause| {
        Some(super::unsaved_replies::next_retry_pause(*pause))
    })
    .take(8)
    .map(|pause| pause.as_secs())
    .collect();
    assert_eq!(pauses, [1, 2, 4, 8, 16, 32, 60, 60]);
}

#[tokio::test]
async fn refused_reply_stays_in_memory_and_is_saved_once_storage_works_703() {
    let mut fixture = Fixture::new();
    fixture.script_provider(vec![complete_reply()]).await;
    // With a filled cache the turn adds its cost in memory, and the later save must not add it
    // a second time.
    fixture.state.emit_cost_summary().await;
    fixture.wait_for_cost_summary().await;
    fixture.refuse_finished_replies();

    let conversation_id = fixture.send(false).await;
    let (level, message) = fixture.wait_for_notification("Reply Not Saved").await;
    assert_eq!(level, NotificationLevel::Error);
    assert!(message.contains("database or disk is full"), "{message}");
    let reply_id = fixture.wait_for_save_state(false).await;
    let summary = fixture.wait_for_cost_summary().await;
    assert_eq!(summary.total_usage.input_tokens, 100);
    let stored = fixture.state.store.get_message(reply_id).expect("row");
    assert!(stored.status.is_in_progress(), "the final write failed");

    // A tree read from SQLite again shows the kept reply and that it is not saved.
    fixture.state.invalidate_cached_tree(conversation_id);
    handle_select_conversation(
        &fixture.state,
        conversation_id,
        fixture.state.begin_selection(None),
    )
    .await;
    let tree = fixture
        .wait_for(|event| match event {
            CoreEvent::ConversationLoaded { tree } => Some(tree.clone()),
            _ => None,
        })
        .await;
    assert_whole_reply(tree.get(reply_id));
    assert_eq!(fixture.wait_for_save_state(false).await, reply_id);

    fixture.accept_finished_replies();
    assert_eq!(fixture.wait_for_save_state(true).await, reply_id);
    let stored = fixture
        .state
        .store
        .load_tree(conversation_id)
        .expect("load");
    assert_whole_reply(stored.get(reply_id));
    let summary = fixture.wait_for_cost_summary().await;
    assert_eq!(summary.total_usage.input_tokens, 100);
    assert_eq!(summary.total_requests, 1);
    assert!(fixture.state.streams.lock().unwrap().unsaved.is_empty());
}

#[tokio::test]
async fn quitting_saves_a_kept_reply_703() {
    let mut fixture = Fixture::new();
    fixture.script_provider(vec![complete_reply()]).await;
    fixture.refuse_finished_replies();
    let conversation_id = fixture.send(false).await;
    let reply_id = fixture.wait_for_save_state(false).await;

    fixture.state.shutdown.cancel();
    fixture.accept_finished_replies();
    shutdown_engine(&fixture.state).await;

    let stored = fixture
        .state
        .store
        .load_tree(conversation_id)
        .expect("load");
    assert_whole_reply(stored.get(reply_id));
}

/// The save ends between the read of the old row and the look at the kept replies.
#[tokio::test]
async fn a_chat_read_while_a_kept_reply_is_saved_has_the_whole_reply() {
    let mut fixture = Fixture::new();
    fixture.script_provider(vec![complete_reply()]).await;
    fixture.refuse_finished_replies();
    let conversation_id = fixture.send(false).await;
    let reply_id = fixture.wait_for_save_state(false).await;
    fixture.accept_finished_replies();

    let state = Arc::clone(&fixture.state);
    *fixture.state.after_tree_load_hook.lock().unwrap() = Some(Box::new(move || {
        state
            .save_unsaved_reply_blocking(reply_id)
            .expect("storage works again");
    }));
    let tree = fixture
        .state
        .load_tree_blocking(conversation_id)
        .expect("load");
    assert_whole_reply(tree.get(reply_id));
    assert!(fixture.state.streams.lock().unwrap().unsaved.is_empty());
}

/// Checkpoints of a continued reply only append, so the row must hold the whole first part.
#[tokio::test]
async fn continuing_a_kept_reply_stores_it_as_a_whole_first() {
    let part = |text: &str, reason: &str| {
        let body = sse(&[
            serde_json::json!({
                "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": reason}],
            }),
            usage_chunk(100, 10),
        ]);
        ("200 OK", body)
    };
    let mut fixture = Fixture::new();
    fixture
        .script_provider(vec![
            part("First half", "length"),
            part(", second half", "stop"),
        ])
        .await;
    fixture.refuse_finished_replies();
    let conversation_id = fixture.send(false).await;
    let reply_id = fixture.wait_for_save_state(false).await;
    let continue_reply = || {
        handle_continue_reply(
            &fixture.state,
            ContinueReplyParams {
                conversation_id,
                assistant_message_id: reply_id,
                provider_id: None,
                params: ModelParams::default(),
                use_knowledge: false,
                tool_scope: fixture
                    .state
                    .request_tool_scope(shale_core::ActivePreset::None),
            },
        )
    };

    continue_reply().await;
    assert!(
        !fixture
            .state
            .is_message_streaming(conversation_id, reply_id)
    );
    assert_eq!(fixture.state.streams.lock().unwrap().unsaved.len(), 1);

    fixture.accept_finished_replies();
    continue_reply().await;
    assert!(fixture.state.streams.lock().unwrap().unsaved.is_empty());
    let stored = fixture.state.store.get_message(reply_id).expect("row");
    assert!(stored.content.starts_with("First half"), "{stored:?}");

    fixture.wait_for_notification("Continue Failed").await;
    fixture
        .wait_for(|event| match event {
            CoreEvent::StreamFinished { status, .. } => {
                (*status == MessageStatus::Complete).then_some(())
            }
            _ => None,
        })
        .await;
    let stored = fixture.state.store.get_message(reply_id).expect("row");
    assert_eq!(stored.content, "First half, second half");
    let summary = fixture.state.store.compute_cost_summary().expect("summary");
    assert_eq!(summary.total_usage.input_tokens, 200);
}

/// The text leaves memory, but the tokens were paid for.
#[tokio::test]
async fn deleting_a_kept_reply_keeps_only_its_usage() {
    let mut fixture = Fixture::new();
    fixture.script_provider(vec![complete_reply()]).await;
    fixture.refuse_finished_replies();
    let conversation_id = fixture.send(false).await;
    let reply_id = fixture.wait_for_save_state(false).await;

    handle_delete_message(&fixture.state, conversation_id, reply_id).await;
    assert!(fixture.state.streams.lock().unwrap().unsaved.is_empty());
    let summary = fixture.state.store.compute_cost_summary().expect("summary");
    assert_eq!(summary.total_usage.input_tokens, 100);
    assert_eq!(summary.total_requests, 1);
}

/// The reply is deleted after a retry has stored it, but before that took it off the list.
#[tokio::test]
async fn deleting_a_kept_reply_while_it_is_being_saved_counts_its_usage_once() {
    let mut fixture = Fixture::new();
    fixture.script_provider(vec![complete_reply()]).await;
    fixture.refuse_finished_replies();
    fixture.send(false).await;
    let reply_id = fixture.wait_for_save_state(false).await;
    fixture.accept_finished_replies();

    let state = Arc::clone(&fixture.state);
    let (stored_tx, stored_rx) = tokio::sync::oneshot::channel();
    let (go_on_tx, go_on_rx) = std::sync::mpsc::channel::<()>();
    // The steps of `save_unsaved_reply_blocking`.
    let save = tokio::task::spawn_blocking(move || {
        let write = Arc::clone(&state.streams.lock().unwrap().unsaved_write);
        let _write_guard = write.lock().unwrap();
        let reply = {
            let reg = state.streams.lock().unwrap();
            let reply = &reg.unsaved[&reply_id];
            (reply.message.clone(), reply.counted.clone())
        };
        reply.1.save(&state.store, &reply.0).expect("save");
        stored_tx.send(()).expect("test waits");
        go_on_rx.recv().expect("test lives");
        let mut reg = state.streams.lock().unwrap();
        reg.unsaved.remove(&reply_id).is_some()
    });
    stored_rx.await.expect("the reply is stored");

    let state = Arc::clone(&fixture.state);
    let delete = tokio::spawn(async move { state.forget_unsaved_messages(&[reply_id]).await });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    go_on_tx.send(()).expect("save waits");
    assert!(save.await.expect("save"), "the deletion waits for the save");
    delete.await.expect("delete");

    assert!(fixture.state.streams.lock().unwrap().unsaved.is_empty());
    let summary = fixture.state.store.compute_cost_summary().expect("summary");
    assert_eq!(summary.total_usage.input_tokens, 100);
    assert_eq!(summary.total_requests, 1);
}

/// The user's rename lands between the title task's last check and its write.
#[tokio::test]
async fn name_given_during_automatic_titling_wins_700() {
    let (state, _events) = test_engine_state();
    let conversation = Conversation::new("How do I bake bread");
    let id = conversation.id;
    let source = Message::user(id, None, "How do I bake bread?");
    let source_id = source.id;
    state.store.create_conversation(&conversation).unwrap();
    state.store.insert_message(&source).unwrap();
    let title = || state.store.get_conversation(id).unwrap().title;
    let refine = |replaced: &str| {
        let replaced = replaced.to_owned();
        persist_refined_title(&state, id, replaced, "Baking Bread".into(), source_id, 0)
    };

    // The title changed after the title task had read it.
    state
        .store
        .set_automatic_title(id, "Bread for beginners", source_id)
        .unwrap();
    refine("How do I bake bread").await;
    assert_eq!(title(), "Bread for beginners");
    refine("Bread for beginners").await;
    assert_eq!(title(), "Baking Bread");

    handle_rename_conversation(&state, id, "My bread notes".into()).await;
    // The title task made its check before the rename was recorded in memory.
    state.manually_renamed_conversations.lock().unwrap().clear();
    refine("Baking Bread").await;
    assert_eq!(title(), "My bread notes");
}

#[tokio::test]
async fn failed_tool_round_keeps_the_usage_of_every_round_once_710() {
    let tool_round = || {
        let body = sse(&[
            serde_json::json!({
                "choices": [{
                    "index": 0,
                    "delta": {"tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "missing_tool", "arguments": "{}"},
                    }]},
                    "finish_reason": "tool_calls",
                }],
            }),
            usage_chunk(100, 10),
        ]);
        ("200 OK", body)
    };
    let refused = (
        "400 Bad Request",
        r#"{"error":{"message":"bad"}}"#.to_owned(),
    );
    // The OpenAI client reports usage only at the end of a stream, so this round has none.
    let broken_stream = (
        "200 OK",
        sse(&[serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": "Hal"}, "finish_reason": "error"}],
        })]),
    );

    for failure in [refused, broken_stream] {
        let mut fixture = Fixture::new();
        fixture.script_provider(vec![tool_round(), failure]).await;
        fixture.state.emit_cost_summary().await;
        fixture.wait_for_cost_summary().await;
        fixture.send(false).await;

        let (message_id, usage) = fixture
            .wait_for(|event| match event {
                CoreEvent::StreamError {
                    message_id, usage, ..
                } => Some((*message_id, *usage)),
                _ => None,
            })
            .await;
        let expected = TokenUsage {
            input_tokens: 100,
            output_tokens: 10,
            ..TokenUsage::default()
        };
        assert_eq!(usage, Some(expected));
        let stored = fixture.state.store.get_message(message_id).unwrap();
        assert!(matches!(stored.status, MessageStatus::Error(_)));
        assert_eq!(stored.usage, Some(expected));
        let summary = fixture.wait_for_cost_summary().await;
        assert_eq!(summary.total_usage, expected);
        assert_eq!(summary.total_requests, 1);
    }
}

#[tokio::test]
async fn failed_knowledge_search_is_reported_and_the_reply_goes_on_697() {
    let mut fixture = Fixture::new();
    let docs = fixture.dir.path().join("docs");
    std::fs::create_dir(&docs).unwrap();
    std::fs::write(docs.join("animals.md"), "A zebra has stripes.").unwrap();
    let folder = fixture
        .state
        .store
        .add_knowledge_folder("docs", &docs)
        .unwrap();
    fixture
        .state
        .store
        .index_knowledge_folder(&folder.id)
        .unwrap();
    fixture.script_provider(vec![complete_reply()]).await;
    fixture.sql("DROP TABLE knowledge_chunks_fts;");

    fixture.send(true).await;
    let (level, _) = fixture
        .wait_for_notification("Local Knowledge Unavailable")
        .await;
    assert_eq!(level, NotificationLevel::Warning);
    let status = fixture
        .wait_for(|event| match event {
            CoreEvent::StreamFinished { status, .. } => Some(status.clone()),
            _ => None,
        })
        .await;
    assert_eq!(status, MessageStatus::Complete);

    handle_search_knowledge_preview(&fixture.state, "zebra".into(), Vec::new(), 8).await;
    fixture
        .wait_for_notification("Knowledge Search Failed")
        .await;

    // The legacy mode skips the check of triggers that name the dropped table.
    fixture.sql("PRAGMA legacy_alter_table=ON; ALTER TABLE knowledge_documents RENAME TO moved;");
    handle_list_indexed_files(&fixture.state, String::new(), 50).await;
    fixture
        .wait_for_notification("Indexed Files Unavailable")
        .await;
}

#[tokio::test]
async fn unusable_embedding_model_is_reported_once_697() {
    let mut fixture = Fixture::new();
    let mut preferences = AppPreferences::default();
    preferences.knowledge_embeddings.enabled = true;
    preferences.knowledge_embeddings.endpoint_url = "http://127.0.0.1:11434/api".into();
    preferences.knowledge_embeddings.model = "nomic-embed-text".into();
    super::preferences::write_preferences(&fixture.state.store, &preferences).unwrap();
    *fixture.state.preferences.lock().unwrap() = preferences;

    for _ in 0..2 {
        assert!(
            resolve_knowledge_embedder(&fixture.state, false)
                .await
                .is_none()
        );
    }
    let (level, message) = fixture
        .wait_for_notification("Semantic Embeddings Unavailable")
        .await;
    assert_eq!(level, NotificationLevel::Warning);
    assert!(message.contains("nomic-embed-text"), "{message}");
    assert!(fixture.events.try_recv().is_err(), "reported only once");
}
