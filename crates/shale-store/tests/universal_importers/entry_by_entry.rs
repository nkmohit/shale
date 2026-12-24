//! Exports are split into entries that are parsed one at a time. These tests hold what must
//! not change with it: the result does not depend on the order of keys, and a damaged file
//! saves nothing.

use super::*;

fn titles(json: &str) -> Vec<String> {
    let store = mem_store();
    store.import_auto(json, ImportOptions::default()).unwrap();
    let mut titles: Vec<String> = store
        .list_conversations()
        .unwrap()
        .into_iter()
        .map(|conversation| conversation.title)
        .collect();
    titles.sort();
    titles
}

#[test]
fn cherry_studio_result_does_not_depend_on_the_order_of_keys() {
    let database = r#""indexedDB": {"topics": [{"id": "t1", "messages": [
        {"id": "m1", "role": "user", "blocks": ["b1"]}]}],
        "message_blocks": [{"id": "b1", "type": "main_text", "content": "Hi"}]}"#;
    let flat = r#""topics": [{"id": "t2", "name": "Flat",
        "messages": [{"role": "user", "content": "Yo"}]}]"#;
    let assistants = json!({ "assistants": [{ "topics": [{ "id": "t1", "name": "Stored" }] }] });
    let snapshot = json!({ "assistants": assistants.to_string() }).to_string();
    let storage = json!({ "persist:cherry-studio": snapshot });
    let storage = format!(r#""localStorage": {storage}"#);

    for parts in [
        [database, flat, storage.as_str()],
        [storage.as_str(), flat, database],
        [flat, database, storage.as_str()],
    ] {
        assert_eq!(titles(&format!("{{{}}}", parts.join(","))), ["Stored"]);
    }
}

#[test]
fn a_cherry_studio_block_that_is_linked_repeatedly_is_used_once() {
    let export = json!({ "indexedDB": {
        "topics": [{ "id": "t1", "messages": [
            { "id": "m1", "role": "user", "blocks": ["b1", "b2", "b1", "b1"] }
        ] }],
        "message_blocks": [
            { "id": "b1", "type": "main_text", "content": "First." },
            { "id": "b2", "type": "main_text", "content": "Second." }
        ]
    } });
    let store = mem_store();
    store
        .import_auto(export.to_string().as_str(), ImportOptions::default())
        .unwrap();
    let conversation = store.list_conversations().unwrap().remove(0);
    let tree = store.load_tree(conversation.id).unwrap();
    let content = &tree.all_messages().next().unwrap().content;
    assert_eq!(content.matches("First.").count(), 1, "{content}");
    assert!(content.contains("Second."), "{content}");
}

#[test]
fn chatbox_sessions_are_found_before_and_after_their_list() {
    let list = r#""chat-sessions-list": [{"id": "a", "name": "Listed"}]"#;
    let session = r#""session:a": {"id": "a", "messages": [{"role": "user", "content": "Hi"}]}"#;
    assert_eq!(titles(&format!("{{{list},{session}}}")), ["Listed"]);
    assert_eq!(titles(&format!("{{{session},{list}}}")), ["Listed"]);
}

#[test]
fn the_last_value_of_a_repeated_key_is_used() {
    let chat = |title: &str| {
        format!(
            r#"{{"uuid": "{title}", "name": "Old", "name": "{title}",
                "chat_messages": [{{"sender": "human", "text": "Hi"}}]}}"#
        )
    };
    assert_eq!(titles(&format!("[{}]", chat("New"))), ["New"]);
    let root = format!(
        r#"{{"conversations": [{}], "conversations": [{}]}}"#,
        chat("First"),
        chat("Second")
    );
    assert_eq!(titles(&root), ["Second"]);
}

#[test]
fn damage_in_a_late_entry_saves_nothing() {
    let shale = {
        let conversation = Conversation::new("Good");
        let message = Message::user(conversation.id, None, "Hi");
        let tree = ConversationTree::from_messages(conversation, vec![message]).unwrap();
        export_conversation_json(&tree).unwrap()
    };
    let good = [
        (
            ImportSourceFormat::Claude,
            r#"{"uuid": "c", "chat_messages": [{"sender": "human", "text": "Hi"}]}"#,
        ),
        (
            ImportSourceFormat::OpenWebUi,
            r#"{"id": "w", "chat": {"messages": [{"role": "user", "content": "Hi"}]}}"#,
        ),
        (ImportSourceFormat::ShaleJson, shale.as_str()),
    ];
    for (format, entry) in good {
        let store = mem_store();
        // Detection parses a small file as a whole, so it would refuse these first.
        let options = ImportOptions {
            format_override: Some(format),
            ..ImportOptions::default()
        };
        // Cut off, followed by more text, and half of a surrogate pair, which only shows
        // when the entry itself is parsed.
        for damaged in [
            format!("[{entry}, {{\"uuid\": "),
            format!("[{entry}] []"),
            format!(r#"[{entry}, {{"uuid": "\ud800"}}]"#),
        ] {
            let result = store.import_auto(damaged.as_str(), options.clone());
            assert!(matches!(result, Err(StoreError::Import(_))), "{damaged}");
            assert_eq!(store.count_messages().unwrap(), 0, "{damaged}");
        }
        store
            .import_auto(format!("[{entry}]").as_str(), ImportOptions::default())
            .unwrap();
        assert_eq!(store.count_messages().unwrap(), 1);
    }
}

/// The key by which `serde_json` marks JSON that it keeps as text, plain and escaped.
const RAW_VALUE_KEYS: [&str; 2] = [
    "$serde_json::private::RawValue",
    r"\u0024serde_json::private::Raw\u0056alue",
];

#[test]
fn the_reserved_key_of_the_parser_is_refused() {
    for key in RAW_VALUE_KEYS {
        let hidden = format!(r#"{{"{key}" : "[[0],[0]]"}}"#);
        let claude = format!(
            r#"[{{"uuid": "c", "name": "A", "extra": {hidden},
                "chat_messages": [{{"sender": "human", "text": "Hi"}}]}}]"#
        );
        let store = mem_store();
        let result = store.import_auto(claude.as_str(), ImportOptions::default());
        assert!(matches!(result, Err(StoreError::Import(_))), "{key}");
        assert_eq!(store.count_messages().unwrap(), 0);

        // Only the chat that has it is left out of a ChatGPT export.
        let chat = |id: &str, metadata: &str| {
            format!(
                r#"{{"id": "{id}", "conversation_id": "{id}", "title": "{id}", "create_time": 1.0,
                    "current_node": "n", "mapping": {{"n": {{"id": "n", "parent": null,
                    "children": [], "message": {{"id": "n", "author": {{"role": "user"}},
                    "create_time": 1.0, "metadata": {metadata},
                    "content": {{"content_type": "text", "parts": ["Hi"]}}}}}}}}}}"#
            )
        };
        let chatgpt = format!("[{},{}]", chat("bad", &hidden), chat("good", "{}"));
        assert_eq!(titles(&chatgpt), ["good"], "{key}");
    }
}

#[test]
fn json_inside_strings_of_a_cherry_studio_backup_is_checked_too() {
    let import = |snapshot: String| {
        let export = json!({
            "localStorage": { "persist:cherry-studio": snapshot },
            "indexedDB": {
                "topics": [{ "id": "t1", "messages": [
                    { "id": "m1", "role": "user", "blocks": ["b1"] }
                ] }],
                "message_blocks": [{ "id": "b1", "type": "main_text", "content": "Hi" }]
            }
        });
        titles(&export.to_string())
    };
    let assistants = r#"{"assistants": [{"topics": [{"id": "t1", "name": "Stored"}]}]}"#;
    let snapshot = |extra: &str, assistants: &str| {
        format!(
            r#"{{{extra} "assistants": {}}}"#,
            serde_json::to_string(assistants).unwrap()
        )
    };
    assert_eq!(import(snapshot("", assistants)), ["Stored"]);
    for key in RAW_VALUE_KEYS {
        let hidden = format!(r#""x": {{"{key}": "[0]"}},"#);
        // The chat is imported without the name that this part holds.
        assert_ne!(import(snapshot(&hidden, assistants)), ["Stored"], "{key}");
        let inner = assistants.replacen('{', &format!("{{{hidden}"), 1);
        assert_ne!(import(snapshot("", &inner)), ["Stored"], "{key}");
    }
}

#[test]
fn a_message_whose_text_is_the_reserved_key_is_imported() {
    for key in RAW_VALUE_KEYS {
        let claude = format!(
            r#"[{{"uuid": "c", "name": "Kept",
                "chat_messages": [{{"sender": "human", "text": "{key}"}}]}}]"#
        );
        assert_eq!(titles(&claude), ["Kept"]);
    }
}
