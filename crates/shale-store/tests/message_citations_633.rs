//! Regression tests for issue #633: the Local Knowledge sources of a reply are saved
//! with it, compared with the files on disk, and written to exports.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::sync::Arc;

use shale_core::{
    Conversation, ConversationTree, KnowledgeCitation, KnowledgeFileStatus, Message, MessageId,
    MessageStatus, ProviderKind,
};
use shale_store::export::parse_conversation_json;
use shale_store::{
    ImportOptions, MemorySecretStore, Store, export_conversation_json,
    export_conversation_markdown, import_auto_file,
};
use tempfile::tempdir;

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

fn citation(index: usize, relative_path: &str) -> KnowledgeCitation {
    KnowledgeCitation {
        citation_index: index,
        folder_id: "folder-1".into(),
        folder_name: "docs".into(),
        relative_path: relative_path.into(),
        start_line: 3,
        end_line: 9,
        excerpt: "Ring frames are 42 bytes.".into(),
        score: 0.5,
        file_hash: Some("00ff".into()),
        ..KnowledgeCitation::default()
    }
}

/// A question and a reply with `citations`. Returns the id of the reply.
fn cited_tree(citations: Vec<KnowledgeCitation>) -> (ConversationTree, MessageId) {
    let conversation = Conversation::new("Cited");
    let id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let question = tree
        .insert_message(Message::user(id, None, "How large?"))
        .unwrap();
    let mut reply = Message::assistant(
        id,
        Some(question),
        ProviderKind::Anthropic,
        "model",
        "42 bytes [1].",
        MessageStatus::Complete,
    );
    reply.citations = citations;
    let reply = tree.insert_message(reply).unwrap();
    (tree, reply)
}

#[test]
fn citations_survive_a_restart_later_updates_and_a_fork() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("shale.db");
    let open = || Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
    let cited = vec![citation(1, "guide/setup.md"), citation(2, "notes.md")];
    let (tree, reply) = cited_tree(Vec::new());
    let conversation_id = tree.conversation().id;
    {
        let store = open();
        store.save_tree(&tree).unwrap();
        store.update_message_citations(reply, &cited).unwrap();
        // The final write of a reply keeps what was saved when it started.
        let mut finished = store.get_message(reply).unwrap();
        finished.content.push_str(" Done.");
        store.update_message(&finished).unwrap();
    }

    let store = open();
    let mut loaded = store.load_tree(conversation_id).unwrap();
    assert_eq!(loaded.get(reply).unwrap().citations, cited);

    let fork = loaded.fork_from(reply, "Fork").unwrap();
    store.save_tree(&fork).unwrap();
    let fork = store.load_tree(fork.conversation().id).unwrap();
    assert_eq!(fork.current_active_path()[1].citations, cited);

    // Editing the question starts a branch without sources and leaves the old one alone.
    let question = loaded.get(reply).unwrap().parent_id.unwrap();
    let edited = loaded
        .edit_and_branch(question, "How small?".into(), Vec::new())
        .unwrap();
    assert!(loaded.get(edited).unwrap().citations.is_empty());
    assert_eq!(loaded.get(reply).unwrap().citations, cited);
}

#[test]
fn cited_files_are_reported_as_unchanged_changed_missing_or_unregistered() {
    let dir = tempdir().unwrap();
    let kb = dir.path().join("kb");
    fs::create_dir_all(kb.join("sub")).unwrap();
    for name in ["same.md", "sub/edited.md", "gone.md", "emptied.md"] {
        fs::write(kb.join(name), format!("zirconium notes in {name}\n")).unwrap();
    }
    fs::write(dir.path().join("outside.md"), "private\n").unwrap();
    let store = mem_store();
    let folder = store.add_knowledge_folder("", &kb).unwrap();
    store.index_knowledge_folder(&folder.id).unwrap();

    let passages = store
        .query_knowledge(None, "zirconium", 6)
        .unwrap()
        .passages;
    assert_eq!(passages.len(), 4);
    let mut citations: Vec<KnowledgeCitation> = passages
        .into_iter()
        .map(|passage| KnowledgeCitation {
            folder_id: passage.folder_id,
            relative_path: passage.relative_path,
            file_hash: Some(passage.content_hash),
            ..KnowledgeCitation::default()
        })
        .collect();
    let folder_id = folder.id.clone();
    let extra = |folder_id: &str, path: &str, hash: Option<&str>| KnowledgeCitation {
        folder_id: folder_id.into(),
        relative_path: path.into(),
        file_hash: hash.map(str::to_owned),
        ..KnowledgeCitation::default()
    };
    citations.push(extra("other", "same.md", Some("00")));
    citations.push(extra(&folder_id, "../outside.md", Some("00")));
    citations.push(extra(&folder_id, "same.md", None));
    let mut page = extra("shale_web", "Page title", None);
    page.url = Some("https://example.com/a".into());
    citations.push(page);

    fs::write(kb.join("sub/edited.md"), "zirconium notes, rewritten\n").unwrap();
    fs::write(kb.join("emptied.md"), "").unwrap();
    fs::remove_file(kb.join("gone.md")).unwrap();

    // The result must not depend on whether the changes were indexed in the meantime.
    for reindex in [false, true] {
        if reindex {
            store.index_knowledge_folder(&folder.id).unwrap();
        }
        store.check_citation_files(&mut citations).unwrap();
        for citation in &citations {
            let expected = match (citation.relative_path.as_str(), &citation.file_hash) {
                _ if citation.url.is_some() => KnowledgeFileStatus::Unknown,
                _ if citation.folder_id == "other" => KnowledgeFileStatus::FolderRemoved,
                ("same.md", Some(_)) => KnowledgeFileStatus::Unchanged,
                ("same.md", None) => KnowledgeFileStatus::Unknown,
                ("sub/edited.md" | "emptied.md", _) => KnowledgeFileStatus::Changed,
                ("gone.md" | "../outside.md", _) => KnowledgeFileStatus::Missing,
                (other, _) => panic!("unexpected citation of {other}"),
            };
            assert_eq!(
                citation.file_status, expected,
                "{} (reindexed: {reindex})",
                citation.relative_path
            );
        }
    }
}

#[test]
fn exports_name_the_sources_without_private_paths() {
    let mut absolute = citation(2, "/Users/sam/secret/plan.md");
    absolute.folder_name = "/Users/sam/secret".into();
    absolute.end_line = absolute.start_line;
    let mut windows = citation(3, r"C:\Users\sam\secret\todo.md");
    windows.excerpt = "x".repeat(2_000);
    windows.score = f32::INFINITY;
    let mut checked = citation(1, "guide/set`up.md");
    checked.file_status = KnowledgeFileStatus::Changed;
    let (tree, reply) = cited_tree(vec![
        checked,
        absolute,
        windows,
        citation(usize::MAX, "bad-number.md"),
    ]);

    let markdown = export_conversation_markdown(&tree);
    assert!(
        markdown.contains(
            "**Sources**\n\n- [1] `docs/guide/set'up.md:3-9`\n- [2] `secret/plan.md:3`\n- [3] `docs/todo.md:3-9`\n"
        ),
        "{markdown}"
    );
    assert!(!markdown.contains("Ring frames"));

    let json = export_conversation_json(&tree).unwrap();
    for text in [&markdown, &json] {
        assert!(
            !text.contains("sam") && !text.contains("bad-number"),
            "{text}"
        );
    }
    assert!(!json.contains("file_status"));

    let parsed = parse_conversation_json(&json).unwrap();
    let citations = &parsed.get(reply).unwrap().citations;
    assert_eq!(citations.len(), 3);
    assert_eq!(citations[0], citation(1, "guide/set`up.md"));
    assert_eq!(citations[1].relative_path, "plan.md");
    assert_eq!(
        citations[2].excerpt.chars().count(),
        KnowledgeCitation::MAX_SAVED_EXCERPT_CHARS
    );
}

#[test]
fn importing_an_export_keeps_its_sources_and_cleans_a_forged_one() {
    let dir = tempdir().unwrap();
    let (tree, reply) = cited_tree(vec![citation(1, "guide/setup.md")]);
    // Imports mark every identifier as foreign.
    let (id, stored_reply) = (tree.conversation().id.to_foreign(), reply.to_foreign());
    let json = export_conversation_json(&tree).unwrap();

    let file = dir.path().join("chat.json");
    fs::write(&file, &json).unwrap();
    let store = mem_store();
    import_auto_file(&store, &file, ImportOptions::default()).unwrap();
    assert_eq!(
        store
            .load_tree(id)
            .unwrap()
            .get(stored_reply)
            .unwrap()
            .citations,
        [citation(1, "guide/setup.md")]
    );

    let forged = json.replace("guide/setup.md", "../../etc/passwd");
    assert_ne!(forged, json);
    fs::write(&file, forged).unwrap();
    let store = mem_store();
    import_auto_file(&store, &file, ImportOptions::default()).unwrap();
    let imported = store.load_tree(id).unwrap();
    assert_eq!(
        imported.get(stored_reply).unwrap().citations[0].relative_path,
        "passwd"
    );
}

/// Numbers continue after the web sources of earlier messages in a chat.
#[test]
fn exports_keep_sources_with_high_numbers_and_web_pages() {
    let mut page = citation(33, "AC/DC `live`");
    page.folder_id = "shale_web".into();
    page.folder_name = "Web".into();
    page.file_hash = None;
    page.url = Some("https://example.com/s/secret-token?key=1".into());
    let (tree, reply) = cited_tree(vec![citation(32, "guide/setup.md"), page.clone()]);

    let markdown = export_conversation_markdown(&tree);
    assert!(
        markdown.contains(
            "**Sources**\n\n- [32] `docs/guide/setup.md:3-9`\n- [33] `AC/DC 'live'` <https://example.com>\n"
        ),
        "{markdown}"
    );
    let json = export_conversation_json(&tree).unwrap();
    assert!(!json.contains("secret-token"));

    let dir = tempdir().unwrap();
    let file = dir.path().join("chat.json");
    let import = |json: &str| {
        fs::write(&file, json).unwrap();
        let store = mem_store();
        import_auto_file(&store, &file, ImportOptions::default()).unwrap();
        let tree = store
            .load_tree(tree.conversation().id.to_foreign())
            .unwrap();
        tree.get(reply.to_foreign()).unwrap().citations.clone()
    };
    page.url = Some("https://example.com".into());
    assert_eq!(import(&json), [citation(32, "guide/setup.md"), page]);
    let forged = json.replace("https://example.com", "file:///etc/passwd");
    assert_ne!(forged, json);
    assert_eq!(import(&forged), [citation(32, "guide/setup.md")]);
}

#[test]
fn a_conversation_with_damaged_sources_still_opens() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("shale.db");
    let store = Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
    let (tree, reply) = cited_tree(vec![citation(1, "guide/setup.md")]);
    store.save_tree(&tree).unwrap();
    for damaged in ["[{", "{}", r#"[{"citation_index":"one"}]"#] {
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("UPDATE messages SET citations_json = ?1", [damaged])
            .unwrap();
        let loaded = store.load_tree(tree.conversation().id).unwrap();
        let message = loaded.get(reply).unwrap();
        assert_eq!(message.content, "42 bytes [1].");
        assert!(message.citations.is_empty(), "{damaged}");
    }
}
