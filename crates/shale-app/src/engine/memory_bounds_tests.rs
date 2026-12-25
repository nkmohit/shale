//! The caches of whole trees and of finished replies are limited by bytes (issue #619).

use std::sync::atomic::AtomicBool;

use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, ConversationTree, Message,
    MessageStatus, ToolCallOutput, ToolCallRecord,
};
use tokio::sync::Mutex as AsyncMutex;

use super::conversations::{handle_create_conversation, handle_select_conversation};
use super::resume::RunUsage;
use super::terminal_snapshots::run_terminal_snapshot_expiry;
use super::tests::test_engine_state;
use super::unsaved_replies::save_finished_reply;
use super::*;

const MIB: usize = 1024 * 1024;

fn picture(bytes: usize) -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: "screenshot.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: bytes as u64,
        path: None,
        data_base64: Some("A".repeat(bytes)),
        blob_sha256: None,
    }
}

fn tree_with_picture(bytes: usize) -> ConversationTree {
    let mut tree = ConversationTree::new(Conversation::new("Pictures"));
    let mut message = Message::user(tree.conversation().id, None, "Look at this");
    message.attachments = vec![picture(bytes)];
    tree.insert_message(message).expect("insert picture");
    tree
}

/// A tree with a picture and a reply that is still being written.
fn streaming_tree_with_picture(bytes: usize) -> (ConversationTree, Message) {
    let mut tree = tree_with_picture(bytes);
    let reply = Message::assistant(
        tree.conversation().id,
        tree.conversation().active_leaf,
        ProviderKind::OpenAiCompatible,
        "mock-model",
        "",
        MessageStatus::Streaming,
    );
    tree.insert_message(reply.clone()).expect("insert reply");
    (tree, reply)
}

fn tool_call_with_output(bytes: usize) -> ToolCallRecord {
    let mut call = ToolCallRecord::pending(
        "files",
        "read_file",
        serde_json::json!({ "path": "notes.txt", "lines": [1, 2, 3] }),
    );
    call.output = Some(ToolCallOutput {
        parts: Vec::new(),
        content: "x".repeat(bytes),
        is_error: false,
        structured_content: None,
    });
    call
}

fn finish(state: &EngineState, reply: &Message) {
    assert!(state.finalize_stream_and_emit(
        reply.conversation_id,
        reply.id,
        &AtomicBool::new(false),
        reply,
        CoreEvent::StreamFinished {
            pricing: None,
            conversation_id: reply.conversation_id,
            message_id: reply.id,
            usage: None,
            latency: None,
            status: MessageStatus::Complete,
        },
    ));
}

fn cached_bytes(state: &EngineState) -> usize {
    let cache = state.tree_cache.lock().expect("lock tree cache");
    assert_eq!(
        cache.total_bytes(),
        cache.recounted_bytes(),
        "the running total must match the trees in the cache"
    );
    cache.total_bytes()
}

fn is_cached(state: &EngineState, id: ConversationId) -> bool {
    state
        .tree_cache
        .lock()
        .expect("lock tree cache")
        .contains(id)
}

#[test]
fn eight_picture_heavy_trees_do_not_pile_up() {
    let (state, _event_rx) = test_engine_state();
    for _ in 0..MAX_CACHED_TREES {
        let tree = tree_with_picture(20 * MIB);
        let id = tree.conversation().id;
        state.mark_conversation_shown(None, id);
        state.cache_tree(tree);
        assert!(is_cached(&state, id), "the shown chat stays cached");
        assert!(
            cached_bytes(&state) < 21 * MIB,
            "only the shown chat may exceed the budget"
        );
    }

    // Opening an empty chat releases the last heavy one.
    let empty = ConversationTree::new(Conversation::new("Empty"));
    state.mark_conversation_shown(None, empty.conversation().id);
    state.cache_tree(empty);
    assert!(cached_bytes(&state) <= MAX_CACHED_TREE_BYTES);
}

/// Another window's choice does not release a chat that is still on screen.
#[test]
fn every_window_keeps_its_shown_chat_until_it_closes() {
    let (state, _event_rx) = test_engine_state();
    let second_window = Some(WindowId::new());
    let show = |window_id| {
        let tree = tree_with_picture(MAX_CACHED_TREE_BYTES);
        let id = tree.conversation().id;
        state.mark_conversation_shown(window_id, id);
        state.cache_tree(tree);
        id
    };
    let first = show(None);
    let second = show(second_window);
    assert!(is_cached(&state, first) && is_cached(&state, second));

    state.forget_shown_conversation(second_window);
    assert!(is_cached(&state, first));
    assert!(!is_cached(&state, second));
}

#[test]
fn light_trees_are_still_limited_by_count() {
    let (state, _event_rx) = test_engine_state();
    let ids: Vec<ConversationId> = (0..=MAX_CACHED_TREES)
        .map(|_| {
            let tree = tree_with_picture(16);
            let id = tree.conversation().id;
            state.cache_tree(tree);
            id
        })
        .collect();
    assert!(!is_cached(&state, ids[0]), "the oldest tree is dropped");
    assert!(ids[1..].iter().all(|&id| is_cached(&state, id)));
    cached_bytes(&state);
}

#[test]
fn shown_streaming_and_approval_chats_are_never_dropped() {
    let (state, _event_rx) = test_engine_state();
    let shown = tree_with_picture(MAX_CACHED_TREE_BYTES);
    let shown_id = shown.conversation().id;
    state.mark_conversation_shown(None, shown_id);
    state.cache_tree(shown);

    let (streaming, mut reply) = streaming_tree_with_picture(MAX_CACHED_TREE_BYTES);
    let streaming_id = streaming.conversation().id;
    state.cache_tree(streaming);

    // A call that waits for approval belongs to a reply that is still in progress.
    let (waiting, waiting_reply) = streaming_tree_with_picture(MAX_CACHED_TREE_BYTES);
    let waiting_id = waiting.conversation().id;
    state.cache_tree(waiting);
    state.update_cached_message_tool_calls(
        waiting_id,
        waiting_reply.id,
        &[ToolCallRecord::pending(
            "files",
            "write_file",
            serde_json::json!({ "path": "notes.txt" }),
        )],
    );

    // More chats than the count limit allows, each used more recently than those three.
    for _ in 0..=MAX_CACHED_TREES {
        state.cache_tree(tree_with_picture(MIB));
    }
    for (id, what) in [
        (shown_id, "shown"),
        (streaming_id, "streaming"),
        (waiting_id, "waiting for approval"),
    ] {
        assert!(is_cached(&state, id), "the chat that is {what} must stay");
    }

    // Once its reply is finished, a chat in the background is an ordinary entry again.
    reply.status = MessageStatus::Complete;
    finish(&state, &reply);
    state.cache_tree(tree_with_picture(MIB));
    assert!(!is_cached(&state, streaming_id));
    assert!(is_cached(&state, waiting_id));
    cached_bytes(&state);
}

#[test]
fn byte_count_follows_every_change_to_a_cached_tree() {
    let (state, _event_rx) = test_engine_state();
    let (tree, mut reply) = streaming_tree_with_picture(1024);
    let id = tree.conversation().id;
    let mut conversation = tree.conversation().clone();
    state.cache_tree(tree.clone());
    let initial = cached_bytes(&state);

    for _ in 0..50 {
        state.append_cached_message_content(id, reply.id, "some streamed text", Some("thought"));
        cached_bytes(&state);
    }
    state.update_cached_message_tool_calls(id, reply.id, &[tool_call_with_output(256 * 1024)]);
    assert!(cached_bytes(&state) > initial + 256 * 1024);

    conversation.title = "A considerably longer title than before".into();
    state.update_cached_conversation(&conversation);
    cached_bytes(&state);

    reply.status = MessageStatus::Complete;
    state.update_cached_message(id, &reply);
    assert!(
        cached_bytes(&state) < initial + 1024,
        "a smaller message must give its bytes back"
    );

    // Replacing, taking out and clearing.
    state.cache_tree(tree.clone());
    cached_bytes(&state);
    let _ = state.take_cached_tree(id);
    assert_eq!(cached_bytes(&state), 0);
    state.cache_tree(tree);
    state.clear_tree_cache();
    assert_eq!(cached_bytes(&state), 0);
}

#[test]
fn finished_replies_stay_within_their_byte_budget() {
    let (state, _event_rx) = test_engine_state();
    let mut last = None;
    for _ in 0..=MAX_TERMINAL_SNAPSHOTS {
        let (_, mut reply) = streaming_tree_with_picture(0);
        reply.status = MessageStatus::Complete;
        reply.tool_calls = vec![tool_call_with_output(512 * 1024)];
        finish(&state, &reply);
        let kept = state
            .streams
            .lock()
            .expect("lock streams")
            .last_terminal
            .total_bytes();
        assert!(kept <= MAX_TERMINAL_SNAPSHOT_BYTES, "kept {kept} bytes");
        last = Some(reply);
    }
    let last = last.expect("a reply finished");
    assert!(
        state
            .terminal_message(last.conversation_id, last.id)
            .is_some(),
        "the newest reply is kept"
    );
}

/// Ends the retention time of a finished reply and waits until its copy is gone.
async fn expire_snapshot(state: &Arc<EngineState>, conversation_id: ConversationId) {
    let has_snapshot = || {
        let streams = state.streams.lock().expect("lock streams");
        streams.last_terminal.get(&conversation_id).is_some()
    };
    assert!(has_snapshot());
    state
        .streams
        .lock()
        .expect("lock streams")
        .last_terminal
        .make_all_due();
    let expiry = tokio::spawn(run_terminal_snapshot_expiry(Arc::clone(state)));
    tokio::time::timeout(Duration::from_secs(20), async {
        while has_snapshot() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the finished reply must be released");
    state.shutdown.cancel();
    expiry.await.expect("expiry task ends on shutdown");
}

#[tokio::test]
async fn finished_reply_is_released_after_its_retention_time() {
    let (state, _event_rx) = test_engine_state();
    let (tree, mut reply) = streaming_tree_with_picture(16);
    state.store.save_tree(&tree).expect("save tree");
    reply.status = MessageStatus::Complete;
    reply.content = "Saved by the stream".into();
    state.store.update_message(&reply).expect("save reply");

    finish(&state, &reply);
    expire_snapshot(&state, reply.conversation_id).await;
    let stored = state.store.get_message(reply.id).expect("load reply");
    assert_eq!(stored.content, "Saved by the stream");
}

/// If the stream could not save its result, the copy is the only complete one.
#[tokio::test]
async fn unsaved_finished_reply_is_written_before_its_copy_is_released() {
    let (state, _event_rx) = test_engine_state();
    let (tree, mut reply) = streaming_tree_with_picture(16);
    state.store.save_tree(&tree).expect("save tree");
    reply.status = MessageStatus::Complete;
    reply.content = "Never saved by the stream".into();

    finish(&state, &reply);
    expire_snapshot(&state, reply.conversation_id).await;
    let stored = state.store.get_message(reply.id).expect("load reply");
    assert_eq!(stored.status, MessageStatus::Complete);
    assert_eq!(stored.content, "Never saved by the stream");
}

/// SQLite refused the final write, so its row has only the text of the last checkpoint. The
/// limits and the retention time apply to the copy here, but never to the reply itself.
#[tokio::test]
async fn unsaved_reply_outlives_every_limit_and_is_not_written_twice() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("test.db");
    let (mut state, _event_rx) = test_engine_state();
    let store = Store::open(&path, Arc::clone(&state.secrets)).expect("open file store");
    Arc::get_mut(&mut state)
        .expect("state not shared yet")
        .store = Arc::new(store);
    let sql = |sql: &str| {
        rusqlite::Connection::open(&path)
            .and_then(|conn| conn.execute_batch(sql))
            .expect("run test SQL");
    };

    let (tree, mut unsaved) = streaming_tree_with_picture(16);
    let conversation_id = tree.conversation().id;
    state.store.save_tree(&tree).expect("save tree");
    unsaved.status = MessageStatus::Complete;
    unsaved.content = "Refused by storage".into();
    sql("CREATE TRIGGER refuse BEFORE UPDATE OF status ON messages
         BEGIN SELECT RAISE(FAIL, 'database or disk is full'); END;");
    let kept = save_finished_reply(
        &state,
        &unsaved,
        &RunUsage::WholeMessage,
        &AtomicBool::new(false),
        &AsyncMutex::new(()),
    )
    .await;
    assert!(kept);
    sql("DROP TRIGGER refuse;");
    let assert_whole_reply_is_loaded = || {
        let loaded = state
            .load_tree_blocking(conversation_id)
            .expect("load tree");
        let reply = loaded.get(unsaved.id).expect("reply");
        assert_eq!(reply.status, MessageStatus::Complete);
        assert_eq!(reply.content, "Refused by storage");
    };

    // Storage works again, but only the retries of the unsaved list may write the reply.
    // They also take away its "Not saved" mark.
    finish(&state, &unsaved);
    expire_snapshot(&state, conversation_id).await;
    let stored = state.store.get_message(unsaved.id).expect("load reply");
    assert!(stored.status.is_in_progress());
    assert_whole_reply_is_loaded();

    // Later replies push the copy out by size and by count.
    finish(&state, &unsaved);
    for output_bytes in [MAX_TERMINAL_SNAPSHOT_BYTES; 2]
        .into_iter()
        .chain([16; MAX_TERMINAL_SNAPSHOTS])
    {
        let (_, mut reply) = streaming_tree_with_picture(0);
        reply.status = MessageStatus::Complete;
        reply.tool_calls = vec![tool_call_with_output(output_bytes)];
        finish(&state, &reply);
    }
    let has_snapshot = {
        let streams = state.streams.lock().expect("lock streams");
        streams.last_terminal.get(&conversation_id).is_some()
    };
    assert!(!has_snapshot);
    assert_whole_reply_is_loaded();
}

/// The steps of the issue, through the command handlers and SQLite.
#[tokio::test]
async fn leaving_picture_heavy_chats_releases_them() {
    let (state, _event_rx) = test_engine_state();
    let mut ids = Vec::new();
    for _ in 0..6 {
        let tree = tree_with_picture(6 * MIB);
        state.store.save_tree(&tree).expect("save tree");
        ids.push(tree.conversation().id);
    }
    for &id in ids.iter().chain(&ids) {
        let selection_seq = state.begin_selection(None);
        handle_select_conversation(&state, id, selection_seq).await;
        assert!(is_cached(&state, id));
        assert!(cached_bytes(&state) <= MAX_CACHED_TREE_BYTES);
    }

    // With blob-backed attachments, reloading a picture-heavy chat stays lazy
    // and well under the in-memory tree budget.
    let heavy = tree_with_picture(2 * MAX_CACHED_TREE_BYTES);
    let heavy_id = heavy.conversation().id;
    state.store.save_tree(&heavy).expect("save tree");
    let selection_seq = state.begin_selection(None);
    handle_select_conversation(&state, heavy_id, selection_seq).await;
    assert!(is_cached(&state, heavy_id));
    assert!(cached_bytes(&state) < MIB);

    // An oversized tree whose in-memory text exceeds `MAX_CACHED_TREE_BYTES`
    // is still evicted as soon as the user moves to another conversation.
    let text_heavy_conv = Conversation::new("Heavy text");
    let text_heavy_id = text_heavy_conv.id;
    let mut text_heavy = ConversationTree::new(text_heavy_conv);
    let text_msg = Message::user(text_heavy_id, None, "x".repeat(MAX_CACHED_TREE_BYTES + MIB));
    text_heavy.insert_message(text_msg).expect("insert text");
    state.store.save_tree(&text_heavy).expect("save text tree");
    let selection_seq = state.begin_selection(None);
    handle_select_conversation(&state, text_heavy_id, selection_seq).await;
    assert!(is_cached(&state, text_heavy_id));

    handle_create_conversation(&state, None, Conversation::new("Empty"), None).await;
    assert!(!is_cached(&state, text_heavy_id));
    assert!(cached_bytes(&state) < MIB);
}
