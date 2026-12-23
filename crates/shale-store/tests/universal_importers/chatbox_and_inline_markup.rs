//! Current Chatbox export layouts (#452), and inline reasoning markup and attachments
//! of Open WebUI, Cherry Studio, Chatbox, and JSONL imports (#453).
//!
//! All fixtures are synthetic.

use std::io::Write as _;

use flate2::{Compression, Crc, write::DeflateEncoder};
use serde_json::Value;
use shale_store::{StoreResult, importers::ImportReport};

use super::*;

const SECRET: &str = "sk-live-do-not-import-this-secret-value-9999";

/// One archive member of a synthetic ZIP file.
struct Member {
    name: String,
    data: Vec<u8>,
    deflate: bool,
    /// Overrides the declared uncompressed size.
    declared_size: Option<u32>,
    corrupt_crc: bool,
}

impl Member {
    fn new(name: &str, data: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.to_owned(),
            data: data.into(),
            deflate: true,
            declared_size: None,
            corrupt_crc: false,
        }
    }
}

fn build_zip(members: &[Member]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for member in members {
        let mut crc = Crc::new();
        crc.update(&member.data);
        let crc = if member.corrupt_crc {
            !crc.sum()
        } else {
            crc.sum()
        };
        let payload = if member.deflate {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&member.data).unwrap();
            encoder.finish().unwrap()
        } else {
            member.data.clone()
        };
        let method: u16 = if member.deflate { 8 } else { 0 };
        let size = member
            .declared_size
            .unwrap_or_else(|| u32::try_from(member.data.len()).unwrap());
        let offset = u32::try_from(out.len()).unwrap();

        // Fields shared by the local and the central header.
        let mut common = Vec::new();
        common.extend(20u16.to_le_bytes()); // version needed
        common.extend(0u16.to_le_bytes()); // flags
        common.extend(method.to_le_bytes());
        common.extend(0u32.to_le_bytes()); // time and date
        common.extend(crc.to_le_bytes());
        common.extend(u32::try_from(payload.len()).unwrap().to_le_bytes());
        common.extend(size.to_le_bytes());
        common.extend(u16::try_from(member.name.len()).unwrap().to_le_bytes());
        common.extend(0u16.to_le_bytes()); // extra field length

        out.extend(b"PK\x03\x04");
        out.extend(&common);
        out.extend(member.name.as_bytes());
        out.extend(&payload);

        directory.extend(b"PK\x01\x02");
        directory.extend(20u16.to_le_bytes()); // version made by
        directory.extend(&common);
        directory.extend([0u8; 10]); // comment length, disk, attributes
        directory.extend(offset.to_le_bytes());
        directory.extend(member.name.as_bytes());
    }
    let directory_offset = u32::try_from(out.len()).unwrap();
    out.extend(&directory);
    let count = u16::try_from(members.len()).unwrap();
    out.extend(b"PK\x05\x06");
    out.extend(0u32.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend(u32::try_from(directory.len()).unwrap().to_le_bytes());
    out.extend(directory_offset.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

fn message(id: &str, role: &str, content: &str) -> Value {
    json!({ "id": id, "role": role, "content": content })
}

/// A question with a current answer and one regenerated alternative.
fn forks() -> Value {
    json!({
        "u1": {
            "position": 0,
            "lists": [
                { "id": "l0", "messages": [] },
                { "id": "l1", "messages": [message("a1-alt", "assistant", "Second answer")] }
            ]
        }
    })
}

fn v1_export() -> Value {
    json!({
        "configVersion": 15,
        "__exported_items": ["conversations"],
        "settings": { "openaiKey": SECRET },
        "chat-sessions-list": [{ "id": "s1", "name": "Forked chat" }],
        "session:s1": {
            "id": "s1",
            "messages": [
                message("u1", "user", "Question"),
                message("a1", "assistant", "First answer")
            ],
            "messageForksHash": forks()
        }
    })
}

fn v3_session_jsonl() -> String {
    [
        json!({ "id": "s1", "name": "Forked chat", "messageForksHash": forks() }),
        message("u1", "user", "Question"),
        message("a1", "assistant", "First answer"),
    ]
    .map(|record| record.to_string())
    .join("\n")
}

/// Settings entry that cannot be read without an error, so a successful import
/// proves that it was never opened.
fn unreadable_settings() -> Member {
    Member {
        corrupt_crc: true,
        ..Member::new("settings.json", json!({ "openaiKey": SECRET }).to_string())
    }
}

fn only_tree(store: &Store) -> ConversationTree {
    let summaries = store.list_conversations().unwrap();
    assert_eq!(summaries.len(), 1);
    store.load_tree(summaries[0].id).unwrap()
}

fn sibling_texts(tree: &ConversationTree, id: shale_core::MessageId) -> Vec<String> {
    let (_, _, siblings) = tree.siblings(id);
    siblings
        .iter()
        .map(|id| tree.get(*id).unwrap().content.clone())
        .collect()
}

fn active_texts(tree: &ConversationTree) -> Vec<&str> {
    tree.current_active_path()
        .iter()
        .map(|m| m.content.as_str())
        .collect()
}

fn assert_forked_chat(store: &Store, report: &ImportReport) {
    assert_eq!(report.format, ImportSourceFormat::Chatbox);
    assert_eq!(report.conversations_imported, 1, "{report:?}");
    assert_eq!(report.messages_imported, 3, "{report:?}");
    let tree = only_tree(store);
    assert_eq!(tree.conversation().title, "Forked chat");
    assert_eq!(active_texts(&tree), ["Question", "First answer"]);
    let answer = tree.current_active_path()[1];
    assert_eq!(answer.role, Role::Assistant);
    assert_eq!(
        sibling_texts(&tree, answer.id),
        ["First answer", "Second answer"]
    );
}

fn import(store: &Store, payload: &Value) -> ImportReport {
    store
        .import_auto(&payload.to_string(), ImportOptions::default())
        .unwrap()
}

#[test]
fn chatbox_v1_json_imports_forks_as_siblings_and_ignores_settings() {
    for payload in [
        v1_export().to_string(),
        serde_json::to_string_pretty(&v1_export()).unwrap(),
    ] {
        assert_eq!(
            detect_import_format(payload.as_bytes()).unwrap(),
            ImportSourceFormat::Chatbox
        );
        let store = mem_store();
        let report = store
            .import_auto(&payload, ImportOptions::default())
            .unwrap();
        assert_forked_chat(&store, &report);
        assert!(store.search_messages(SECRET, 10).unwrap().0.is_empty());
    }
}

#[test]
fn chatbox_v1_is_detected_by_session_keys_and_in_large_files() {
    let mut without_list = v1_export();
    without_list
        .as_object_mut()
        .unwrap()
        .remove("chat-sessions-list");
    without_list["session:s1"]["name"] = json!("Forked chat");
    let store = mem_store();
    let report = import(&store, &without_list);
    assert_forked_chat(&store, &report);

    // The first session alone exceeds the prefix that detection inspects.
    let big = "x".repeat(FORMAT_SNIFF_PREFIX_BYTES + 1);
    for key in ["session:s1", "__exported_items"] {
        let text = format!("{{\"{key}\": \"{big}\"}}");
        assert_eq!(
            detect_import_format(text.as_bytes()).unwrap(),
            ImportSourceFormat::Chatbox
        );
    }
}

#[test]
fn chatbox_v1_reports_listed_sessions_without_messages() {
    let mut payload = v1_export();
    payload["chat-sessions-list"] =
        json!([{ "id": "gone" }, { "id": "s1", "name": "Forked chat" }]);
    let store = mem_store();
    let report = import(&store, &payload);
    assert_forked_chat(&store, &report);
    assert_eq!(report.skipped, 1);
    assert!(report.warnings.iter().any(|w| w.contains("gone")));
}

#[test]
fn chatbox_v3_zip_imports_forks_and_never_reads_settings() {
    for deflate in [true, false] {
        for prefix in ["", "backup/"] {
            let archive = build_zip(&[
                unreadable_settings(),
                Member {
                    deflate,
                    ..Member::new(&format!("{prefix}sessions/s1.jsonl"), v3_session_jsonl())
                },
            ]);

            let store = mem_store();
            let report = store
                .import_auto(&archive, ImportOptions::default())
                .unwrap();
            assert_forked_chat(&store, &report);

            let dir = tempdir().unwrap();
            let path = dir.path().join("backup.zip");
            std::fs::write(&path, &archive).unwrap();
            let store = mem_store();
            let report = import_auto_file(&store, &path, ImportOptions::default()).unwrap();
            assert_forked_chat(&store, &report);
        }
    }
}

#[test]
fn chatbox_v3_extracted_directory_imports_and_reimport_is_skipped() {
    let dir = tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    std::fs::write(sessions.join("s1.jsonl"), v3_session_jsonl()).unwrap();
    std::fs::write(dir.path().join("settings.json"), SECRET).unwrap();

    let store = mem_store();
    let report = import_auto_file(&store, dir.path(), ImportOptions::default()).unwrap();
    assert_forked_chat(&store, &report);
    let again = import_auto_file(&store, &sessions, ImportOptions::default()).unwrap();
    assert_eq!((again.conversations_imported, again.skipped), (0, 1));
}

#[cfg(unix)]
#[test]
fn chatbox_directory_import_ignores_symlinked_sessions() {
    let outside = tempdir().unwrap();
    let target = outside.path().join("private.jsonl");
    std::fs::write(&target, v3_session_jsonl()).unwrap();
    let dir = tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    std::os::unix::fs::symlink(&target, sessions.join("s1.jsonl")).unwrap();
    assert!(import_auto_file(&mem_store(), dir.path(), ImportOptions::default()).is_err());
}

#[test]
fn chatbox_session_records_may_be_wrapped_or_hold_a_whole_session() {
    let wrapped = [
        json!({ "type": "session", "session": { "id": "s1", "name": "Forked chat", "messageForksHash": forks() } }),
        json!({ "type": "message", "message": message("u1", "user", "Question") }),
        json!({ "type": "message", "message": message("a1", "assistant", "First answer") }),
    ]
    .map(|record| record.to_string())
    .join("\r\n");
    let mut whole = v1_export()["session:s1"].clone();
    whole["name"] = json!("Forked chat");

    for text in [wrapped, whole.to_string()] {
        let archive = build_zip(&[Member::new("sessions/s1.jsonl", text)]);
        let store = mem_store();
        let report = store
            .import_auto(&archive, ImportOptions::default())
            .unwrap();
        assert_forked_chat(&store, &report);
    }
}

#[test]
fn chatbox_zip_with_v1_json_imports() {
    let archive = build_zip(&[
        unreadable_settings(),
        Member::new("backup-v1.json", v1_export().to_string()),
    ]);
    let store = mem_store();
    let report = store
        .import_auto(&archive, ImportOptions::default())
        .unwrap();
    assert_forked_chat(&store, &report);
}

#[test]
fn chatbox_damaged_session_line_keeps_the_rest() {
    let text = format!("{}\n{{broken", v3_session_jsonl());
    let archive = build_zip(&[
        Member::new("sessions/bad.jsonl", vec![0xFF, 0xFE]),
        Member::new("sessions/s1.jsonl", text),
    ]);
    let store = mem_store();
    let report = store
        .import_auto(&archive, ImportOptions::default())
        .unwrap();
    assert_forked_chat(&store, &report);
    assert_eq!(report.skipped, 1);
    assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
}

#[test]
fn chatbox_fork_on_an_answer_nested_forks_and_threads_become_branches() {
    let payload = json!({
        "session:s1": {
            "name": "Everything",
            "messages": [
                message("u1", "user", "Current question"),
                message("a1", "assistant", "Current answer")
            ],
            "threads": [{
                "id": "t1",
                "name": "Older",
                "messages": [
                    message("tu", "user", "Older question"),
                    message("ta", "assistant", "Older answer")
                ]
            }],
            "messageForksHash": {
                // Keyed by the answer itself: the alternative replaces it.
                "a1": { "lists": [{ "messages": [
                    message("a1-alt", "assistant", "Other answer"),
                    message("u2", "user", "Follow-up")
                ] }] },
                // The pivot only exists inside another alternative.
                "u2": { "lists": [
                    { "messages": [message("a2", "assistant", "Reply one")] },
                    { "messages": [message("a3", "assistant", "Reply two")] }
                ] },
                "missing": { "lists": [{ "messages": [message("x", "user", "Lost")] }] }
            }
        }
    });
    let store = mem_store();
    let report = import(&store, &payload);
    assert_eq!(report.messages_imported, 8, "{report:?}");
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("1 Chatbox message fork"))
    );

    let tree = only_tree(&store);
    assert_eq!(active_texts(&tree), ["Current question", "Current answer"]);
    let path: Vec<_> = tree.current_active_path().iter().map(|m| m.id).collect();
    assert_eq!(
        sibling_texts(&tree, path[0]),
        ["Older question", "Current question"]
    );
    assert_eq!(
        sibling_texts(&tree, path[1]),
        ["Current answer", "Other answer"]
    );
    let reply = tree
        .all_messages()
        .find(|m| m.content == "Reply one")
        .unwrap();
    assert_eq!(sibling_texts(&tree, reply.id), ["Reply one", "Reply two"]);
    let parent = tree.get(reply.parent_id.unwrap()).unwrap();
    assert_eq!(parent.content, "Follow-up");
}

#[test]
fn chatbox_fork_list_repeating_the_current_path_adds_no_copies() {
    let mut payload = v1_export();
    payload["session:s1"]["messageForksHash"]["u1"]["lists"][0]["messages"] =
        json!([message("a1", "assistant", "First answer")]);
    let store = mem_store();
    let report = import(&store, &payload);
    assert_forked_chat(&store, &report);
}

fn zip_error(archive: &[u8], options: ImportOptions) -> String {
    let result: StoreResult<_> = mem_store().import_auto(archive, options);
    match result {
        Err(StoreError::Import(message)) => message,
        other => panic!("expected an import error, got {other:?}"),
    }
}

#[test]
fn zip_import_rejects_unsafe_paths() {
    for name in [
        "../sessions/s1.jsonl",
        "sessions/../../s1.jsonl",
        "/sessions/s1.jsonl",
        "..\\sessions\\s1.jsonl",
        "C:\\sessions\\s1.jsonl",
        "",
    ] {
        let archive = build_zip(&[
            Member::new("sessions/s1.jsonl", v3_session_jsonl()),
            Member::new(name, "x"),
        ]);
        let error = zip_error(&archive, ImportOptions::default());
        assert!(error.contains("unsafe entry path"), "{name}: {error}");
    }
}

#[test]
fn zip_import_caps_entry_count_and_decompressed_size() {
    let many: Vec<Member> = (0..20_001)
        .map(|i| Member {
            deflate: false,
            ..Member::new(&format!("sessions/{i}.jsonl"), "")
        })
        .collect();
    let error = zip_error(&build_zip(&many), ImportOptions::default());
    assert!(error.contains("20001 entries"), "{error}");

    let limited = || ImportOptions {
        max_bytes: 64 * 1024,
        ..ImportOptions::default()
    };
    let bomb = vec![b' '; 1024 * 1024];
    let declared = build_zip(&[Member::new("sessions/s1.jsonl", bomb.clone())]);
    assert!(declared.len() < 64 * 1024);
    assert!(zip_error(&declared, limited()).contains("maximum allowed limit"));

    // A header that understates the size must not let the stream inflate further.
    let lying = build_zip(&[Member {
        declared_size: Some(10),
        ..Member::new("sessions/s1.jsonl", bomb)
    }]);
    assert!(zip_error(&lying, limited()).contains("does not match its size"));

    // The limit covers all sessions together, not each one.
    let half = vec![b' '; 40 * 1024];
    let several = build_zip(&[
        Member::new("sessions/a.jsonl", half.clone()),
        Member::new("sessions/b.jsonl", half),
    ]);
    assert!(zip_error(&several, limited()).contains("maximum allowed limit"));
}

#[test]
fn zip_import_rejects_damaged_and_unrelated_archives() {
    let valid = build_zip(&[Member::new("sessions/s1.jsonl", v3_session_jsonl())]);
    for len in 4..valid.len() {
        zip_error(&valid[..len], ImportOptions::default());
    }
    let corrupt = build_zip(&[Member {
        corrupt_crc: true,
        ..Member::new("sessions/s1.jsonl", v3_session_jsonl())
    }]);
    assert!(zip_error(&corrupt, ImportOptions::default()).contains("checksum"));

    let unrelated = build_zip(&[Member::new("conversations.json", "[]")]);
    let error = zip_error(&unrelated, ImportOptions::default());
    assert!(error.contains("extract the archive"), "{error}");
}

fn message_by_role(tree: &ConversationTree, role: Role) -> &Message {
    tree.all_messages().find(|m| m.role == role).unwrap()
}

#[test]
fn open_webui_moves_inline_reasoning_and_maps_files() {
    let payload = json!([{
        "id": "ow",
        "title": "Sky",
        "chat": { "history": { "currentId": "a", "messages": {
            "u": {
                "id": "u", "parentId": null, "childrenIds": ["a"], "role": "user",
                "content": "Why is the sky blue?",
                "files": [
                    { "type": "image", "url": "data:image/png;base64,aGVsbG8=" },
                    { "type": "file", "name": "notes.pdf", "file": {
                        "filename": "notes.pdf",
                        "meta": { "name": "notes.pdf", "content_type": "application/pdf", "size": 1234 }
                    } }
                ]
            },
            "a": {
                "id": "a", "parentId": "u", "childrenIds": [], "role": "assistant",
                "content": "<details type=\"reasoning\" done=\"true\" duration=\"2\">\n<summary>Thought for 2 seconds</summary>\nRayleigh scattering\n</details>\nBecause of Rayleigh scattering."
            }
        } } }
    }]);
    let store = mem_store();
    let report = import(&store, &payload);
    let tree = only_tree(&store);

    let answer = message_by_role(&tree, Role::Assistant);
    assert_eq!(answer.content, "Because of Rayleigh scattering.");
    assert_eq!(answer.reasoning.as_deref(), Some("Rayleigh scattering"));

    let question = message_by_role(&tree, Role::User);
    assert_eq!(question.content, "Why is the sky blue?");
    let files: Vec<_> = question
        .attachments
        .iter()
        .map(|a| (a.name.as_str(), a.mime_type.as_str(), a.kind, a.size_bytes))
        .collect();
    assert_eq!(
        files,
        [
            ("image", "image/png", AttachmentKind::Image, 5),
            ("notes.pdf", "application/pdf", AttachmentKind::File, 1234),
        ]
    );
    assert!(question.attachments.iter().all(|a| a.data_base64.is_none()));
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.starts_with("2 attachment(s)")),
        "{:?}",
        report.warnings
    );
}

#[test]
fn cherry_blocks_map_to_attachments_and_inline_think_moves_to_reasoning() {
    let payload = json!({
        "indexedDB": {
            "topics": [{ "id": "t", "name": "Cherry", "messages": [
                { "id": "u", "role": "user", "blocks": ["b1", "b2"] },
                { "id": "a", "role": "assistant", "blocks": ["b3"] }
            ] }],
            "message_blocks": [
                { "id": "b1", "messageId": "u", "type": "image", "url": "data:image/webp;base64,AAAA" },
                { "id": "b2", "messageId": "u", "type": "file", "file": {
                    "name": "0f3c.txt", "origin_name": "C:\\Users\\someone\\plan.txt",
                    "path": "/Users/someone/plan.txt", "size": 42, "type": "text"
                } },
                { "id": "b3", "messageId": "a", "type": "main_text",
                  "content": "<think>\nLook at both.\n</think>\n\nDone." }
            ]
        }
    });
    let store = mem_store();
    let report = import(&store, &payload);
    let tree = only_tree(&store);

    // A message made of attachments only must survive with a visible body.
    let question = message_by_role(&tree, Role::User);
    assert_eq!(question.content, "*[image omitted]*\n*[file omitted]*");
    assert_eq!(question.attachments[0].mime_type, "image/webp");
    let file = &question.attachments[1];
    assert_eq!((file.name.as_str(), file.size_bytes), ("plan.txt", 42));
    assert_eq!(file.path, None);

    let answer = message_by_role(&tree, Role::Assistant);
    assert_eq!(answer.content, "Done.");
    assert_eq!(answer.reasoning.as_deref(), Some("Look at both."));
    assert!(!report.warnings.is_empty());
}

#[test]
fn chatbox_and_jsonl_split_think_and_chatbox_keeps_attachment_metadata() {
    let payload = json!({ "session:s1": { "messages": [
        {
            "id": "u", "role": "user",
            "contentParts": [
                { "type": "text", "text": "Describe this" },
                { "type": "image", "storageKey": "picture:1" }
            ],
            "files": [{ "name": "data.csv", "fileType": "text/csv" }]
        },
        message("a", "assistant", "<think>A cat.</think>It is a cat.")
    ] } });
    let store = mem_store();
    import(&store, &payload);
    let tree = only_tree(&store);
    let question = message_by_role(&tree, Role::User);
    assert_eq!(question.content, "Describe this");
    assert_eq!(question.attachments.len(), 2);
    assert_eq!(question.attachments[0].kind, AttachmentKind::Image);
    assert_eq!(question.attachments[1].mime_type, "text/csv");
    let answer = message_by_role(&tree, Role::Assistant);
    assert_eq!(answer.content, "It is a cat.");
    assert_eq!(answer.reasoning.as_deref(), Some("A cat."));

    let jsonl = format!(
        "{}\n{}",
        message("u", "user", "Hi"),
        message("a", "assistant", "<think>Greet.</think>Hello.")
    );
    let store = mem_store();
    store.import_auto(&jsonl, ImportOptions::default()).unwrap();
    let tree = only_tree(&store);
    let answer = message_by_role(&tree, Role::Assistant);
    assert_eq!(answer.content, "Hello.");
    assert_eq!(answer.reasoning.as_deref(), Some("Greet."));
}
