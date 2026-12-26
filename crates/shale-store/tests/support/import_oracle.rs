//! Consistency checks that must hold after every successful import.
//!
//! Shared by `tests/proptest_importers.rs` and, through `#[path]`, by the
//! `fuzz/` crate, so both check exactly the same properties.

use std::collections::HashSet;
use std::sync::Arc;

use shale_core::{ConversationId, ConversationTree, Message};
use shale_store::{
    ImportOptions, ImportSourceFormat, MemorySecretStore, Store, export_conversation_json,
    import_auto,
};

/// Messages looked up through full-text search per import. Each lookup is one
/// query, so large imports are sampled instead of checked row by row.
const MAX_SEARCH_PROBES: usize = 16;

/// What a store holds at one point in time.
pub struct StoreSnapshot {
    conversations: HashSet<ConversationId>,
    messages: u64,
}

impl StoreSnapshot {
    pub fn capture(store: &Store) -> Self {
        Self {
            conversations: store
                .list_conversations()
                .expect("list conversations")
                .iter()
                .map(|summary| summary.id)
                .collect(),
            messages: store.count_messages().expect("count messages"),
        }
    }
}

/// Checks that an import which reported the given counts wrote exactly that,
/// and that every new conversation opens, is searchable, and survives a Shale
/// JSON export and re-import.
pub fn assert_import_consistent(
    store: &Store,
    before: &StoreSnapshot,
    conversations_imported: u64,
    messages_imported: u64,
    messages_merged: u64,
) {
    // A chat that a file holds twice is merged into the copy imported just before.
    let messages_stored = messages_imported + messages_merged;
    let new: Vec<_> = store
        .list_conversations()
        .expect("list conversations after import")
        .into_iter()
        .filter(|summary| !before.conversations.contains(&summary.id))
        .collect();
    assert_eq!(
        new.len() as u64,
        conversations_imported,
        "report and store disagree on imported conversations"
    );
    assert_eq!(
        store.count_messages().expect("count messages") - before.messages,
        messages_stored,
        "report and store disagree on imported messages"
    );
    if new.is_empty() {
        return;
    }

    let round_trip_store =
        Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("round-trip store");
    let mut search_probes = MAX_SEARCH_PROBES;
    let mut loaded_messages = 0u64;
    for summary in &new {
        let tree = store
            .load_tree(summary.id)
            .unwrap_or_else(|e| panic!("imported conversation does not open: {e}"));
        assert_eq!(
            tree.len(),
            summary.message_count,
            "sidebar message count is wrong"
        );
        loaded_messages += tree.len() as u64;
        assert_active_path_ends_at_leaf(&tree);
        assert_searchable(store, &tree, &mut search_probes);
        assert_json_round_trip(&round_trip_store, &tree);
    }
    assert_eq!(
        loaded_messages, messages_stored,
        "imported messages are not all reachable from their conversations"
    );
}

fn assert_active_path_ends_at_leaf(tree: &ConversationTree) {
    let path = tree.current_active_path();
    let last = path
        .last()
        .expect("imported conversation has no active path");
    assert!(
        path[0].parent_id.is_none(),
        "active path does not start at a root"
    );
    assert!(
        tree.children_of(Some(last.id)).is_empty(),
        "active path stops at a message that has replies"
    );
}

/// Picks a word that Rust and the FTS5 tokenizer are certain to split alike: a
/// run of ASCII letters and digits delimited by other ASCII characters.
fn searchable_word(content: &str) -> Option<&str> {
    content
        .split(|c: char| c.is_ascii() && !c.is_ascii_alphanumeric())
        .find(|word| {
            (1..=64).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

fn assert_searchable(store: &Store, tree: &ConversationTree, probes: &mut usize) {
    for message in tree.all_messages() {
        if *probes == 0 {
            return;
        }
        // Unfinished messages are deliberately left out of the index.
        if message.status.is_in_progress() {
            continue;
        }
        let Some(word) = searchable_word(&message.content) else {
            continue;
        };
        *probes -= 1;
        let (hits, _) = store
            .search_messages(word, usize::MAX)
            .expect("search imported message");
        assert!(
            hits.iter().any(|hit| hit.message_id == Some(message.id)),
            "imported message is missing from full-text search for {word:?}"
        );
    }
}

fn assert_json_round_trip(target: &Store, tree: &ConversationTree) {
    let json = export_conversation_json(tree).expect("export imported conversation");
    let report = import_auto(
        target,
        json.as_bytes(),
        ImportOptions {
            optimize_fts: false,
            ..ImportOptions::default()
        },
    )
    .unwrap_or_else(|e| panic!("exported conversation does not import again: {e}"));
    assert_eq!(report.format, ImportSourceFormat::ShaleJson);
    assert_eq!(report.conversations_imported, 1, "{report:?}");
    assert_eq!(report.messages_imported, tree.len() as u64, "{report:?}");

    let copy = target
        .load_tree(tree.conversation().id)
        .expect("load round-tripped conversation");
    assert_eq!(
        copy.conversation().active_leaf,
        tree.conversation().active_leaf,
        "round trip moved the active branch"
    );
    let content = |tree: &ConversationTree| {
        let mut messages: Vec<Message> = tree.all_messages().cloned().collect();
        messages.sort_by_key(|m| m.id);
        messages
            .into_iter()
            .map(|m| (m.id, m.parent_id, m.role, m.content, m.created_at))
            .collect::<Vec<_>>()
    };
    assert_eq!(content(&copy), content(tree), "round trip changed messages");
}
