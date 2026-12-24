//! Property-based adversarial tests for Shale's 8-format chat import detector
//! and bounded importer pipeline.
//!
//! Every successful import is checked against the store it wrote to; see
//! [`import_oracle`].

#![allow(clippy::expect_used, clippy::unwrap_used)]

#[path = "support/import_oracle.rs"]
mod import_oracle;

use std::sync::Arc;

use proptest::prelude::*;
use serde_json::{Map, Value, json};
use shale_core::{Conversation, ConversationTree, Message, MessageId, MessageStatus, ProviderKind};
use shale_store::{
    ImportOptions, ImportSourceFormat, MemorySecretStore, Store, UniversalImportReport,
    detect_import_format, export_conversation_json, import_auto, import_chatgpt_reader,
};

use import_oracle::{StoreSnapshot, assert_import_consistent};

fn memory_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store")
}

/// Imports `payload` twice, the second time as a duplicate, and through the
/// streaming ChatGPT reader. Checks the store after each success and returns
/// the first report.
fn import_and_check(payload: &[u8]) -> Option<UniversalImportReport> {
    let _ = detect_import_format(payload);
    let store = memory_store();
    let mut first = None;
    for skip_existing in [true, false] {
        let before = StoreSnapshot::capture(&store);
        let options = ImportOptions {
            skip_existing,
            ..ImportOptions::default()
        };
        if let Ok(report) = import_auto(&store, payload, options) {
            assert_import_consistent(
                &store,
                &before,
                report.conversations_imported,
                report.messages_imported,
                report.messages_merged,
            );
            first.get_or_insert(report);
        }
    }

    let stream_store = memory_store();
    let before = StoreSnapshot::capture(&stream_store);
    if let Ok(report) = import_chatgpt_reader(&stream_store, payload) {
        assert_import_consistent(
            &stream_store,
            &before,
            report.imported_conversations,
            report.imported_messages,
            0,
        );
    }
    first
}

/// One node of a generated message graph.
#[derive(Debug, Clone)]
struct GraphNode {
    /// Picks the parent among all nodes; `None` makes this a root.
    parent: Option<prop::sample::Index>,
    content: String,
    assistant: bool,
    time: Option<i32>,
}

fn message_text() -> impl Strategy<Value = String> {
    prop_oneof![
        5 => "[a-z]{1,8} [a-z0-9]{1,8}",
        1 => ".{0,24}",
        // Importers drop blank messages and attach their replies further up.
        2 => Just(String::new()),
    ]
}

fn graph_nodes() -> impl Strategy<Value = Vec<GraphNode>> {
    prop::collection::vec(
        (
            prop::option::weighted(0.85, any::<prop::sample::Index>()),
            message_text(),
            any::<bool>(),
            prop::option::of(any::<i32>()),
        )
            .prop_map(|(parent, content, assistant, time)| GraphNode {
                parent,
                content,
                assistant,
                time,
            }),
        1..12,
    )
}

/// Resolves the parent of every node. Without `allow_cycles` a parent always
/// precedes its children, as in a real export.
fn parents(nodes: &[GraphNode], allow_cycles: bool) -> Vec<Option<usize>> {
    nodes
        .iter()
        .enumerate()
        .map(|(position, node)| {
            let candidates = if allow_cycles { nodes.len() } else { position };
            node.parent
                .filter(|_| candidates > 0)
                .map(|parent| parent.index(candidates))
        })
        .collect()
}

fn children(parents: &[Option<usize>], of: usize) -> Vec<String> {
    (0..parents.len())
        .filter(|&child| parents[child] == Some(of))
        .map(|child| format!("n{child}"))
        .collect()
}

fn role(node: &GraphNode) -> &'static str {
    if node.assistant { "assistant" } else { "user" }
}

fn chatgpt_export(nodes: &[GraphNode], parents: &[Option<usize>], current: Option<usize>) -> Value {
    let mut mapping = Map::new();
    for (position, node) in nodes.iter().enumerate() {
        mapping.insert(
            format!("n{position}"),
            json!({
                "id": format!("n{position}"),
                "parent": parents[position].map(|p| format!("n{p}")),
                "children": children(parents, position),
                "message": {
                    "author": { "role": role(node) },
                    "create_time": node.time,
                    "content": { "content_type": "text", "parts": [node.content] },
                },
            }),
        );
    }
    json!([{
        "id": "conversation",
        "title": "Generated",
        "mapping": mapping,
        "current_node": current.map(|c| format!("n{c}")),
    }])
}

fn open_webui_export(
    nodes: &[GraphNode],
    parents: &[Option<usize>],
    current: Option<usize>,
) -> Value {
    let mut messages = Map::new();
    for (position, node) in nodes.iter().enumerate() {
        messages.insert(
            format!("n{position}"),
            json!({
                "id": format!("n{position}"),
                "parentId": parents[position].map(|p| format!("n{p}")),
                "childrenIds": children(parents, position),
                "role": role(node),
                "content": node.content,
                "timestamp": node.time,
            }),
        );
    }
    json!([{
        "id": "conversation",
        "title": "Generated",
        "chat": { "history": {
            "messages": messages,
            "currentId": current.map(|c| format!("n{c}")),
        } },
    }])
}

fn shale_tree(
    nodes: &[GraphNode],
    parents: &[Option<usize>],
    current: Option<usize>,
) -> ConversationTree {
    let mut conversation = Conversation::new("Generated");
    let ids: Vec<MessageId> = nodes.iter().map(|_| MessageId::new()).collect();
    let messages = nodes
        .iter()
        .enumerate()
        .map(|(position, node)| {
            let parent = parents[position].map(|p| ids[p]);
            let mut message = if node.assistant {
                Message::assistant(
                    conversation.id,
                    parent,
                    ProviderKind::OpenAi,
                    "gpt-4.1",
                    node.content.clone(),
                    MessageStatus::Complete,
                )
            } else {
                Message::user(conversation.id, parent, node.content.clone())
            };
            message.id = ids[position];
            message
        })
        .collect();
    conversation.active_leaf = current.map(|c| ids[c]);
    ConversationTree::from_messages(conversation, messages).expect("generated tree is valid")
}

fn visible_messages(nodes: &[GraphNode]) -> u64 {
    nodes
        .iter()
        .filter(|node| !node.content.trim().is_empty())
        .count() as u64
}

fn text_node(content: &str) -> GraphNode {
    GraphNode {
        parent: None,
        content: content.to_owned(),
        assistant: false,
        time: None,
    }
}

/// The export marks a message that has replies as current: once directly, and
/// once through a blank node that importers drop. Both must open at a reply
/// instead of hiding everything below the marked message.
#[test]
fn current_message_with_replies_opens_at_its_latest_reply() {
    let nodes = ["question", "first answer", "second answer", ""].map(text_node);
    let parents = [None, Some(0), Some(0), Some(0)];
    let shale_nodes = &nodes[..3];
    let shale = shale_tree(shale_nodes, &parents[..3], Some(0));
    for export in [
        chatgpt_export(&nodes, &parents, Some(0)).to_string(),
        chatgpt_export(&nodes, &parents, Some(3)).to_string(),
        open_webui_export(&nodes, &parents, Some(0)).to_string(),
        open_webui_export(&nodes, &parents, Some(3)).to_string(),
        export_conversation_json(&shale).expect("export"),
    ] {
        let store = memory_store();
        import_auto(&store, export.as_str(), ImportOptions::default()).expect("import");
        let id = store.list_conversations().expect("list")[0].id;
        let tree = store.load_tree(id).expect("load");
        let path: Vec<&str> = tree
            .current_active_path()
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(path.len(), 2, "{path:?}");
        assert_eq!(path[0], "question");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn detect_import_format_and_import_auto_never_panic_on_arbitrary_bytes(
        payload in prop::collection::vec(any::<u8>(), 0..2048)
    ) {
        import_and_check(&payload);
    }

    #[test]
    fn import_auto_handles_adversarial_json_markdown_and_jsonl_shapes(
        chunks in prop::collection::vec(
            prop_oneof![
                Just("{\"mapping\":{}}".to_owned()),
                Just("{\"chat_messages\":[]}".to_owned()),
                Just("{\"conversations\":[]}".to_owned()),
                Just("{\"role\":\"user\",\"content\":\"hi\"}\n".to_owned()),
                Just("# Chat Title\n\n**User**: hello\n\n**Assistant**: world\n".to_owned()),
                Just("[{\"id\":\"1\",\"title\":\"t\"}]".to_owned()),
                Just("{[[[".to_owned()),
                Just("null".to_owned()),
                ".{0,40}",
            ],
            0..20
        )
    ) {
        let joined = chunks.concat();
        import_and_check(joined.as_bytes());
    }

}

proptest! {
    // Each case writes several in-memory databases, so fewer cases keep this quick.
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Turn-per-line JSONL with repeated ids, blank turns, and odd timestamps.
    #[test]
    fn jsonl_turns_import_consistently(
        turns in prop::collection::vec(
            (
                message_text(),
                any::<bool>(),
                prop::option::of("[ab]"),
                prop::option::of("[xy]"),
                prop::option::of(any::<i64>()),
            ),
            1..12,
        )
    ) {
        let lines: Vec<String> = turns
            .iter()
            .map(|(content, assistant, id, conversation, time)| {
                json!({
                    "role": if *assistant { "assistant" } else { "user" },
                    "content": content,
                    "id": id,
                    "conversation_id": conversation,
                    "created_at": time,
                })
                .to_string()
            })
            .collect();
        import_and_check(lines.join("\n").as_bytes());
    }

    /// Branching exports with hidden nodes and any node marked as current.
    #[test]
    fn branching_exports_import_consistently(
        nodes in graph_nodes(),
        current in prop::option::of(any::<prop::sample::Index>()),
        allow_cycles in prop::bool::weighted(0.2),
    ) {
        let parents = parents(&nodes, allow_cycles);
        let current = current.map(|c| c.index(nodes.len()));
        let visible = visible_messages(&nodes);
        for (format, export) in [
            (ImportSourceFormat::ChatGpt, chatgpt_export(&nodes, &parents, current)),
            (ImportSourceFormat::OpenWebUi, open_webui_export(&nodes, &parents, current)),
        ] {
            let report = import_and_check(export.to_string().as_bytes());
            if !allow_cycles && visible > 0 {
                let report = report.expect("well-formed export imports");
                prop_assert_eq!(report.format, format);
                prop_assert_eq!(report.conversations_imported, 1);
                prop_assert_eq!(report.messages_imported, visible);
            }
        }
    }

    /// Shale JSON keeps every message, including blank ones.
    #[test]
    fn shale_json_exports_import_consistently(
        nodes in graph_nodes(),
        current in prop::option::of(any::<prop::sample::Index>()),
    ) {
        let parents = parents(&nodes, false);
        let current = current.map(|c| c.index(nodes.len()));
        let tree = shale_tree(&nodes, &parents, current);
        let json = export_conversation_json(&tree).expect("export");
        let report = import_and_check(json.as_bytes()).expect("Shale JSON imports");
        prop_assert_eq!(report.format, ImportSourceFormat::ShaleJson);
        prop_assert_eq!(report.conversations_imported, 1);
        prop_assert_eq!(report.messages_imported, nodes.len() as u64);
    }
}
