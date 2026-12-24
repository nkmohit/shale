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
