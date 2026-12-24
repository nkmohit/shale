//! Regression tests for issue #402: deleting a message subtree from SQLite.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use shale_core::{
    Conversation, ConversationId, CoreError, CostPeriod, Message, MessageId, MessageStatus,
    ProviderKind, TokenUsage,
};
use shale_store::repo::TitleOrigin;
use shale_store::{MemorySecretStore, Store, StoreError};

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

fn user(conv: ConversationId, parent: Option<MessageId>, text: &str, at: DateTime<Utc>) -> Message {
    let mut msg = Message::user(conv, parent, text);
    msg.created_at = at;
    msg
}

fn answer(conv: ConversationId, parent: MessageId, text: &str, at: DateTime<Utc>) -> Message {
    let mut msg = Message::assistant(
        conv,
        Some(parent),
        ProviderKind::OpenAi,
        "gpt-4o",
        text,
        MessageStatus::Complete,
    );
    msg.created_at = at;
    msg.usage = Some(TokenUsage {
        input_tokens: 1_000,
        output_tokens: 500,
        ..TokenUsage::default()
    });
    msg
}

#[test]
fn deleting_a_branch_updates_search_summary_and_leaf_but_keeps_the_spend() {
    let store = mem_store();
    let conv = Conversation::new("Branches");
    store.create_conversation(&conv).unwrap();
    let start = Utc::now() - Duration::minutes(5);
    let at = |secs| start + Duration::seconds(secs);

    let prompt = user(conv.id, None, "prompt", at(0));
    let kept = answer(conv.id, prompt.id, "kept answer", at(1));
    let unwanted = answer(conv.id, prompt.id, "unwanted answer", at(2));
    let secret = user(conv.id, Some(unwanted.id), "zebracredential", at(3));
    let last = answer(conv.id, secret.id, "echo zebracredential", at(4));
    store
        .insert_messages(&[
            prompt.clone(),
            kept.clone(),
            unwanted.clone(),
            secret,
            last.clone(),
        ])
        .unwrap();
    store.set_active_leaf(conv.id, Some(last.id)).unwrap();
    assert_eq!(
        store
            .search_messages("zebracredential", 10)
            .unwrap()
            .0
            .len(),
        2
    );

    let deleted = store
        .delete_message_subtree(unwanted.id, Some(kept.id), None, None)
        .unwrap();
    assert_eq!(deleted, 3);

    assert!(
        store
            .search_messages("zebracredential", 10)
            .unwrap()
            .0
            .is_empty()
    );
    let summary = store.get_conversation_summary(conv.id).unwrap();
    assert_eq!(summary.message_count, 2);
    assert_eq!(summary.preview.as_deref(), Some("kept answer"));

    let tree = store.load_tree(conv.id).unwrap();
    assert_eq!(tree.len(), 2);
    assert_eq!(tree.conversation().active_leaf, Some(kept.id));

    let costs = store
        .compute_cost_summary_for_period(CostPeriod::Last30Days, Utc::now())
        .unwrap();
    assert_eq!(costs.total_requests, 3, "deleted answers were paid for too");

    // Deleting the only root leaves a valid, empty conversation.
    let deleted = store
        .delete_message_subtree(prompt.id, None, None, None)
        .unwrap();
    assert_eq!(deleted, 2);
    let summary = store.get_conversation_summary(conv.id).unwrap();
    assert_eq!(summary.message_count, 0);
    assert_eq!(summary.preview, None);
    assert!(store.load_tree(conv.id).unwrap().is_empty());
}

#[test]
fn an_invalid_next_leaf_rolls_the_whole_deletion_back() {
    let store = mem_store();
    let conv = Conversation::new("Rollback");
    store.create_conversation(&conv).unwrap();
    let prompt = user(conv.id, None, "prompt", Utc::now());
    let reply = answer(conv.id, prompt.id, "reply", Utc::now());
    store
        .insert_messages(&[prompt.clone(), reply.clone()])
        .unwrap();

    // The proposed leaf is itself inside the deleted subtree.
    assert!(matches!(
        store.delete_message_subtree(prompt.id, Some(reply.id), None, Some(("Lost", None))),
        Err(StoreError::Core(CoreError::MessageNotFound(id))) if id == reply.id
    ));
    let tree = store.load_tree(conv.id).unwrap();
    assert_eq!(tree.len(), 2);
    assert_eq!(tree.conversation().title, "Rollback");

    assert!(matches!(
        store.delete_message_subtree(MessageId::new(), None, None, None),
        Err(StoreError::NotFound { .. })
    ));
}

#[test]
fn title_origin_is_recorded_and_a_deleted_source_cannot_name_the_conversation() {
    let store = mem_store();
    let conv = Conversation::new("Created");
    store.create_conversation(&conv).unwrap();
    let prompt = user(conv.id, None, "prompt", Utc::now());
    store
        .insert_messages(std::slice::from_ref(&prompt))
        .unwrap();
    let origin = || store.conversation_title_origin(conv.id).unwrap();
    let title = || store.get_conversation(conv.id).unwrap().title;
    assert_eq!(origin(), TitleOrigin::Unknown);

    assert!(
        store
            .set_automatic_title(conv.id, "Automatic", prompt.id)
            .unwrap()
    );
    assert_eq!(origin(), TitleOrigin::Message(prompt.id));

    store
        .delete_message_subtree(prompt.id, None, None, Some(("New Chat", None)))
        .unwrap();
    assert_eq!(
        (title().as_str(), origin()),
        ("New Chat", TitleOrigin::Unknown)
    );
    assert!(
        !store
            .set_automatic_title(conv.id, "Too late", prompt.id)
            .unwrap()
    );
    assert_eq!(title(), "New Chat");

    store.rename_conversation(conv.id, "Typed").unwrap();
    assert_eq!((title().as_str(), origin()), ("Typed", TitleOrigin::User));
}

/// The tree moves the choice at the parent to a neighbour, which need not be the newest child.
#[test]
fn a_reload_opens_the_neighbour_of_a_deleted_choice() {
    let store = mem_store();
    let conv = Conversation::new("Choices");
    store.create_conversation(&conv).unwrap();
    let start = Utc::now() - Duration::minutes(5);
    let at = |secs| start + Duration::seconds(secs);
    let prompt = user(conv.id, None, "prompt", at(0));
    let viewed = answer(conv.id, prompt.id, "viewed answer", at(1));
    let [x1, x2, x3] = [2, 3, 4].map(|s| user(conv.id, Some(viewed.id), "reply", at(s)));
    let other = answer(conv.id, prompt.id, "other answer", at(5));
    let (a, b, c, d) = (viewed.id, x1.id, x2.id, other.id);
    store
        .insert_messages(&[prompt, viewed, x1, x2, x3, other])
        .unwrap();
    store.set_active_leaf(conv.id, Some(c)).unwrap();
    store.set_active_leaf(conv.id, Some(d)).unwrap();

    let mut tree = store.load_tree(conv.id).unwrap();
    tree.remove_subtree(c).unwrap();
    let choice = tree.branch_choices().find(|&(parent, _)| parent == a);
    assert_eq!(choice, Some((a, b)));
    store
        .delete_message_subtree(c, Some(d), choice, None)
        .unwrap();

    let mut reloaded = store.load_tree(conv.id).unwrap();
    assert_eq!(tree.switch_to_branch(a).unwrap(), b);
    assert_eq!(reloaded.switch_to_branch(a).unwrap(), b);
}
