//! Recovery after a panicked stream task may settle a reply that is still in
//! progress, but must never change a finished one or shorten saved text.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use shale_core::{Conversation, Message, MessageStatus, ProviderKind, ToolCallRecord};
use shale_store::{MemorySecretStore, Store, StoreError};

fn stored_reply(content: &str, status: MessageStatus) -> (Store, Message) {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("open store");
    let conversation = Conversation::new("Interrupted");
    store
        .create_conversation(&conversation)
        .expect("create conversation");
    let mut message = Message::assistant(
        conversation.id,
        None,
        ProviderKind::OpenAiCompatible,
        "mock-model",
        content,
        status,
    );
    message.reasoning = Some("saved reasoning".into());
    store.insert_message(&message).expect("insert message");
    (store, message)
}

fn interrupted(message: &Message, content: &str) -> Message {
    let mut copy = message.clone();
    copy.content = content.into();
    copy.reasoning = None;
    copy.status = MessageStatus::Error("interrupted".into());
    copy
}

#[test]
fn finished_messages_are_left_alone() {
    for status in [
        MessageStatus::Complete,
        MessageStatus::Cancelled,
        MessageStatus::Error("earlier error".into()),
    ] {
        let (store, message) = stored_reply("answer", status);
        let before = store.get_message(message.id).expect("load message");
        let longer = interrupted(&message, "a longer text than the answer");
        assert!(!store.settle_interrupted_message(&longer).expect("settle"));
        assert_eq!(store.get_message(message.id).expect("load message"), before);
    }
}

#[test]
fn in_progress_messages_keep_the_longer_text() {
    for status in [MessageStatus::Pending, MessageStatus::Streaming] {
        // The NUL character ends a text value for the SQLite `length` function.
        for (saved, received, expected) in [
            ("saved text", "", "saved text"),
            ("saved", "saved and received", "saved and received"),
            ("a\0 saved text", "ab", "a\0 saved text"),
        ] {
            let (store, message) = stored_reply(saved, status.clone());
            let copy = interrupted(&message, received);
            assert!(store.settle_interrupted_message(&copy).expect("settle"));
            let after = store.get_message(message.id).expect("load message");
            assert_eq!(after.content, expected);
            assert_eq!(after.reasoning.as_deref(), Some("saved reasoning"));
            assert_eq!(after.status, copy.status);
        }
    }
}

#[test]
fn saved_tool_calls_survive_an_outdated_copy() {
    let (store, message) = stored_reply("", MessageStatus::Streaming);
    let call = ToolCallRecord::pending("files", "read", serde_json::json!({}));
    store
        .update_message_tool_calls(message.id, std::slice::from_ref(&call))
        .expect("save tool call");
    assert!(
        store
            .settle_interrupted_message(&interrupted(&message, ""))
            .expect("settle")
    );
    let after = store.get_message(message.id).expect("load message");
    assert_eq!(after.tool_calls, vec![call]);
}

#[test]
fn a_deleted_message_is_reported_as_missing() {
    let (store, message) = stored_reply("", MessageStatus::Streaming);
    store
        .delete_conversation(message.conversation_id)
        .expect("delete conversation");
    assert!(matches!(
        store.settle_interrupted_message(&interrupted(&message, "")),
        Err(StoreError::NotFound { .. })
    ));
}
