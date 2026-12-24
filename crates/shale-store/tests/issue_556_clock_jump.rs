//! Regression tests for issue #556: sidebar order, previews and branch order must
//! survive a system clock that moves backwards.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use chrono::{Duration, Utc};
use shale_core::{
    Conversation, ConversationId, ConversationTree, Message, MessageId, MessageStatus, ProviderKind,
};
use shale_store::{ImportOptions, MemorySecretStore, Store, export_conversation_json};

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

fn reply(conversation: &Conversation, parent: MessageId, text: &str) -> Message {
    Message::assistant(
        conversation.id,
        Some(parent),
        ProviderKind::OpenAi,
        "gpt-4.1",
        text,
        MessageStatus::Complete,
    )
}

/// A saved conversation whose messages are stamped three hours in the future.
fn chat_from_fast_clock() -> ConversationTree {
    let fast = Utc::now() + Duration::hours(3);
    let mut conversation = Conversation::new("A");
    conversation.created_at = fast;
    conversation.updated_at = fast + Duration::seconds(5);
    let mut tree = ConversationTree::new(conversation.clone());
    let mut prompt = Message::user(conversation.id, None, "Prompt");
    prompt.created_at = fast;
    let prompt_id = tree.insert_message(prompt).unwrap();
    let mut old_reply = reply(&conversation, prompt_id, "Old reply");
    old_reply.created_at = fast + Duration::seconds(5);
    tree.insert_message(old_reply).unwrap();
    tree
}

#[test]
fn sidebar_and_branches_follow_activity_after_clock_correction() {
    let store = mem_store();
    let seeded = chat_from_fast_clock();
    let chat_a = seeded.conversation().clone();
    store.save_tree(&seeded).unwrap();

    // Upgrading alone changes nothing about a saved conversation.
    let mut tree = store.load_tree(chat_a.id).unwrap();
    assert_eq!(tree.subtree_map(), seeded.subtree_map());
    let old_reply_id = chat_a.active_leaf.unwrap();
    let prompt_id = tree.get(old_reply_id).unwrap().parent_id.unwrap();

    // The clock is correct again: regenerate and follow up in A, then chat in B.
    let regenerated = tree
        .insert_new_message(reply(&chat_a, prompt_id, "Regenerated"))
        .unwrap();
    store.insert_message(&regenerated).unwrap();
    let follow_up = Message::user(chat_a.id, Some(regenerated.id), "Follow-up");
    let follow_up = tree.insert_new_message(follow_up).unwrap();
    store.insert_message(&follow_up).unwrap();

    let chat_b = Conversation::new("B");
    store.create_conversation(&chat_b).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    store
        .insert_message(&Message::user(chat_b.id, None, "Newest"))
        .unwrap();

    let sidebar = store.list_conversations().unwrap();
    let titles: Vec<&str> = sidebar.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(titles, ["B", "A"]);
    assert_eq!(sidebar[1].preview.as_deref(), Some("Follow-up"));
    assert!(sidebar[1].updated_at <= Utc::now());
    assert_eq!(
        store.load_tree(chat_a.id).unwrap().siblings(regenerated.id),
        (1, 2, vec![old_reply_id, regenerated.id])
    );
}

/// Creates an empty conversation last active `hours` from now, and returns its id.
fn chat_active_in(store: &Store, title: &str, hours: i64, pinned: bool) -> ConversationId {
    let mut conversation = Conversation::new(title);
    conversation.updated_at = Utc::now() + Duration::hours(hours);
    conversation.pinned = pinned;
    store.create_conversation(&conversation).unwrap();
    conversation.id
}

fn write_to(store: &Store, id: ConversationId) {
    let stored = store.insert_message(&Message::user(id, None, "Hi"));
    assert_eq!(
        stored.unwrap(),
        store.get_conversation(id).unwrap().updated_at
    );
}

fn sidebar_titles(store: &Store) -> Vec<String> {
    let sidebar = store.list_conversations().unwrap();
    sidebar.into_iter().map(|c| c.title).collect()
}

#[test]
fn writing_after_a_clock_correction_never_moves_a_chat_down() {
    let store = mem_store();
    chat_active_in(&store, "Year ahead", 24 * 365, false);
    let a = chat_active_in(&store, "A", 4, false);
    let b = chat_active_in(&store, "B", 3, false);
    let c = chat_active_in(&store, "C", -1, false);
    let order = ["Year ahead", "A", "B", "C"];
    assert_eq!(sidebar_titles(&store), order);

    // A stays above B, which was also used while the clock was fast.
    write_to(&store, a);
    assert_eq!(sidebar_titles(&store), order);
    let updated_at = |id| store.get_conversation(id).unwrap().updated_at;
    assert_eq!(updated_at(a), updated_at(b) + Duration::microseconds(1));

    // Nothing holds B up any more, so it gets the correct time, and so does A after it.
    write_to(&store, b);
    assert_eq!(sidebar_titles(&store), order);
    assert!(updated_at(b) <= Utc::now());
    write_to(&store, a);
    assert!(updated_at(a) <= Utc::now());

    // From here on the sidebar follows activity again.
    std::thread::sleep(std::time::Duration::from_millis(2));
    write_to(&store, c);
    assert_eq!(sidebar_titles(&store), ["Year ahead", "C", "A", "B"]);
}

#[test]
fn a_pinned_chat_does_not_hold_up_an_unpinned_one() {
    let store = mem_store();
    chat_active_in(&store, "Pinned", 3, true);
    let a = chat_active_in(&store, "A", 4, false);
    write_to(&store, a);
    assert!(store.get_conversation(a).unwrap().updated_at <= Utc::now());
}

#[test]
fn imported_future_timestamps_are_clamped_to_the_import_time() {
    let store = mem_store();
    let source = chat_from_fast_clock();
    let json = export_conversation_json(&source).unwrap();
    store
        .import_auto(json.as_bytes(), ImportOptions::default())
        .unwrap();

    let imported = store
        .load_tree(source.conversation().id.to_foreign())
        .unwrap();
    let now = Utc::now();
    assert!(imported.conversation().updated_at <= now);
    assert!(imported.all_messages().all(|m| m.created_at <= now));
    let messages_of = |tree: &ConversationTree| -> Vec<_> {
        let nodes = tree.subtree_map();
        nodes
            .into_iter()
            .map(|node| {
                (
                    node.message_id.to_foreign(),
                    node.parent_id.map(|id| id.to_foreign()),
                )
            })
            .collect()
    };
    assert_eq!(messages_of(&imported), messages_of(&source));
}

#[test]
fn future_timestamps_merged_into_an_existing_chat_are_clamped() {
    let store = mem_store();
    let import = |tree: &ConversationTree| {
        let json = export_conversation_json(tree).unwrap();
        store
            .import_auto(json.as_bytes(), ImportOptions::default())
            .unwrap()
    };
    let mut source = chat_from_fast_clock();
    import(&source);

    let chat = source.conversation().clone();
    let mut added = Message::user(chat.id, chat.active_leaf, "Added later");
    added.created_at = Utc::now() + Duration::hours(4);
    let added_id = source.insert_message(added).unwrap();
    source.conversation_mut().updated_at = Utc::now() + Duration::hours(4);
    let report = import(&source);
    assert_eq!(report.messages_merged, 1);

    let merged = store.load_tree(chat.id.to_foreign()).unwrap();
    let now = Utc::now();
    assert!(merged.conversation().updated_at <= now);
    assert!(merged.get(added_id.to_foreign()).unwrap().created_at <= now);
    assert!(merged.all_messages().all(|m| m.created_at <= now));
}

#[test]
fn imported_chatgpt_future_timestamps_are_clamped_to_the_import_time() {
    let store = mem_store();
    let future = (Utc::now() + Duration::days(30)).timestamp();
    let json = serde_json::json!([{
        "conversation_id": "future-chat",
        "title": "Future",
        "create_time": future,
        "update_time": future + 10,
        "current_node": "reply",
        "mapping": {
            "prompt": {
                "id": "prompt", "parent": null, "children": ["reply"],
                "message": {
                    "id": "prompt", "author": { "role": "user" }, "create_time": future,
                    "content": { "content_type": "text", "parts": ["Question"] }
                }
            },
            "reply": {
                "id": "reply", "parent": "prompt", "children": [],
                "message": {
                    "id": "reply", "author": { "role": "assistant" }, "create_time": future + 5,
                    "content": { "content_type": "text", "parts": ["Answer"] }
                }
            }
        }
    }]);
    store
        .import_auto(json.to_string().as_bytes(), ImportOptions::default())
        .unwrap();

    let sidebar = store.list_conversations().unwrap();
    assert_eq!(sidebar.len(), 1);
    assert_eq!(sidebar[0].preview.as_deref(), Some("Answer"));
    let now = Utc::now();
    assert!(sidebar[0].updated_at <= now);
    let imported = store.load_tree(sidebar[0].id).unwrap();
    assert!(imported.all_messages().all(|m| m.created_at <= now));
}
