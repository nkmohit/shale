use std::io::{BufWriter, Read, Write};
use std::path::PathBuf;

use rusqlite::Connection;

use super::*;

#[test]
fn streaming_multi_megabyte_json_exports_import_with_exact_parity() {
    let dir = tempdir().unwrap();
    let filler = "lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(64);

    // 1. Claude multi-megabyte export (150 conversations x 6 messages = 900 messages, >3 MiB)
    {
        let path = dir.path().join("claude_large.json");
        let mut w = BufWriter::new(std::fs::File::create(&path).unwrap());
        let conv_count = 150usize;
        w.write_all(b"[").unwrap();
        for c in 0..conv_count {
            if c > 0 {
                w.write_all(b",").unwrap();
            }
            let mut msgs = Vec::with_capacity(6);
            for m in 0..6usize {
                let is_user = m % 2 == 0;
                let sentinel = format!("claude_scale_c{c}_m{m}");
                let blocks = if is_user {
                    json!([{ "type": "text", "text": format!("Prompt {sentinel} {filler}") }])
                } else {
                    json!([
                        { "type": "thinking", "thinking": format!("Reasoning for {sentinel}") },
                        { "type": "text", "text": format!("Reply {sentinel} {filler}") }
                    ])
                };
                msgs.push(json!({
                    "uuid": format!("claude-msg-{c}-{m}"),
                    "sender": if is_user { "human" } else { "assistant" },
                    "content": blocks,
                    "model": "claude-sonnet-4-20250514",
                    "created_at": format!("2025-05-01T{:02}:{:02}:{:02}Z", c / 60, c % 60, m)
                }));
            }
            serde_json::to_writer(
                &mut w,
                &json!({
                    "uuid": format!("claude-conv-{c}"),
                    "name": format!("Claude Scale Chat {c}"),
                    "created_at": "2025-05-01T00:00:00Z",
                    "chat_messages": msgs
                }),
            )
            .unwrap();
        }
        w.write_all(b"]").unwrap();
        w.flush().unwrap();
        drop(w);

        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_len > 3 * 1024 * 1024,
            "expected >3 MiB Claude fixture, got {file_len} bytes"
        );

        let store = mem_store();
        let report = store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap();
        assert_eq!(report.format, ImportSourceFormat::Claude);
        assert_eq!(report.conversations_imported, conv_count as u64);
        assert_eq!(report.messages_imported, (conv_count * 6) as u64);
        assert_eq!(report.skipped, 0);

        let (first_hits, _) = store.search_messages("claude_scale_c0_m5", 5).unwrap();
        assert_eq!(first_hits.len(), 1);
        let (last_hits, _) = store.search_messages("claude_scale_c149_m5", 5).unwrap();
        assert_eq!(last_hits.len(), 1);

        let last_tree = store.load_tree(last_hits[0].conversation_id).unwrap();
        assert_eq!(last_tree.conversation().title, "Claude Scale Chat 149");
        let last_path = last_tree.current_active_path();
        assert_eq!(last_path.len(), 6);
        assert_eq!(
            last_path[5].reasoning.as_deref(),
            Some("Reasoning for claude_scale_c149_m5")
        );
        assert_eq!(last_path[5].provider_id, Some(ProviderKind::Anthropic));
    }

    // 2. Cherry Studio multi-megabyte IndexedDB export (150 topics x 4 messages, >2 MiB)
    {
        let path = dir.path().join("cherry_large.json");
        let mut w = BufWriter::new(std::fs::File::create(&path).unwrap());
        let topic_count = 150usize;
        let ls_topics: Vec<_> = (0..topic_count)
            .map(|c| json!({ "id": format!("cherry-topic-{c}"), "name": format!("Cherry Topic {c}") }))
            .collect();
        let persist_root = json!({
            "assistants": json!({ "assistants": [{ "id": "a1", "topics": ls_topics }] }).to_string()
        });

        w.write_all(b"{\"version\":5,\"localStorage\":{\"persist:cherry-studio\":")
            .unwrap();
        serde_json::to_writer(&mut w, &persist_root.to_string()).unwrap();
        w.write_all(b"},\"indexedDB\":{\"unused_blobs\":{\"huge\":\"")
            .unwrap();
        w.write_all(&vec![b'x'; 128 * 1024]).unwrap();
        w.write_all(b"\"},\"topics\":[").unwrap();
        for c in 0..topic_count {
            if c > 0 {
                w.write_all(b",").unwrap();
            }
            let msgs: Vec<_> = (0..4usize)
                .map(|m| {
                    json!({
                        "id": format!("ch-m-{c}-{m}"),
                        "role": if m % 2 == 0 { "user" } else { "assistant" },
                        "blocks": [format!("ch-blk-{c}-{m}")],
                        "model": { "id": "gemini-2.5-pro" },
                        "createdAt": 1735689600000i64 + (c as i64 * 10_000) + (m as i64 * 1000)
                    })
                })
                .collect();
            serde_json::to_writer(
                &mut w,
                &json!({ "id": format!("cherry-topic-{c}"), "messages": msgs }),
            )
            .unwrap();
        }
        w.write_all(b"],\"message_blocks\":[").unwrap();
        let mut first_blk = true;
        for c in 0..topic_count {
            for m in 0..4usize {
                if !first_blk {
                    w.write_all(b",").unwrap();
                }
                first_blk = false;
                serde_json::to_writer(
                    &mut w,
                    &json!({
                        "id": format!("ch-blk-{c}-{m}"),
                        "messageId": format!("ch-m-{c}-{m}"),
                        "type": "main_text",
                        "content": format!("cherry_scale_c{c}_m{m} {filler}")
                    }),
                )
                .unwrap();
            }
        }
        w.write_all(b"]}}").unwrap();
        w.flush().unwrap();
        drop(w);

        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_len > 2 * 1024 * 1024,
            "expected >2 MiB Cherry Studio fixture, got {file_len} bytes"
        );

        let store = mem_store();
        let report = store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap();
        assert_eq!(report.format, ImportSourceFormat::CherryStudio);
        assert_eq!(report.conversations_imported, topic_count as u64);
        assert_eq!(report.messages_imported, (topic_count * 4) as u64);
        assert_eq!(report.skipped, 0);

        let (hits, _) = store.search_messages("cherry_scale_c149_m3", 5).unwrap();
        assert_eq!(hits.len(), 1);
        let tree = store.load_tree(hits[0].conversation_id).unwrap();
        assert_eq!(tree.conversation().title, "Cherry Topic 149");
        assert_eq!(
            tree.current_active_path()[3].provider_id,
            Some(ProviderKind::Google)
        );
    }

    // 3. Chatbox multi-megabyte export with large ignored settings/secrets block (>2 MiB)
    {
        let path = dir.path().join("chatbox_large.json");
        let mut w = BufWriter::new(std::fs::File::create(&path).unwrap());
        let session_count = 150usize;
        w.write_all(
            b"{\"settings\":{\"openaiKey\":\"sk-secret-streaming-never-read\",\"padding\":\"",
        )
        .unwrap();
        w.write_all(&vec![b'z'; 64 * 1024]).unwrap();
        w.write_all(b"\"},\"chat-sessions\":[").unwrap();
        for c in 0..session_count {
            if c > 0 {
                w.write_all(b",").unwrap();
            }
            let msgs: Vec<_> = (0..4usize)
                .map(|m| {
                    let is_user = m % 2 == 0;
                    if is_user {
                        json!({
                            "id": format!("cb-m-{c}-{m}"),
                            "role": "user",
                            "content": format!("chatbox_scale_c{c}_m{m} {filler}"),
                            "timestamp": 1735689600000i64 + (c as i64 * 10_000) + (m as i64 * 1000)
                        })
                    } else {
                        json!({
                            "id": format!("cb-m-{c}-{m}"),
                            "role": "assistant",
                            "contentParts": [
                                { "type": "reasoning", "text": format!("Think cb {c}-{m}") },
                                { "type": "text", "text": format!("chatbox_scale_c{c}_m{m} {filler}") }
                            ],
                            "model": "openai/gpt-4.1",
                            "timestamp": 1735689600000i64 + (c as i64 * 10_000) + (m as i64 * 1000)
                        })
                    }
                })
                .collect();
            serde_json::to_writer(
                &mut w,
                &json!({
                    "id": format!("cb-sess-{c}"),
                    "name": format!("Chatbox Scale {c}"),
                    "messages": msgs
                }),
            )
            .unwrap();
        }
        w.write_all(b"]}").unwrap();
        w.flush().unwrap();
        drop(w);

        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_len > 2 * 1024 * 1024,
            "expected >2 MiB Chatbox fixture, got {file_len} bytes"
        );

        let store = mem_store();
        let report = store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap();
        assert_eq!(report.format, ImportSourceFormat::Chatbox);
        assert_eq!(report.conversations_imported, session_count as u64);
        assert_eq!(report.messages_imported, (session_count * 4) as u64);
        assert_eq!(report.skipped, 0);

        let (secret_hits, _) = store
            .search_messages("sk-secret-streaming-never-read", 5)
            .unwrap();
        assert!(secret_hits.is_empty());
        let (last_hits, _) = store.search_messages("chatbox_scale_c149_m3", 5).unwrap();
        assert_eq!(last_hits.len(), 1);
    }

    // 4. Open WebUI multi-megabyte branching export (150 chats x 4 nodes = 600 messages, >2 MiB)
    {
        let path = dir.path().join("openwebui_large.json");
        let mut w = BufWriter::new(std::fs::File::create(&path).unwrap());
        let conv_count = 150usize;
        w.write_all(b"[").unwrap();
        for c in 0..conv_count {
            if c > 0 {
                w.write_all(b",").unwrap();
            }
            let base_ts = 1735689600i64 + (c as i64 * 100);
            serde_json::to_writer(
                &mut w,
                &json!({
                    "id": format!("owui-scale-{c}"),
                    "title": format!("OpenWebUI Scale {c}"),
                    "created_at": base_ts,
                    "chat": {
                        "models": ["gpt-4.1"],
                        "history": {
                            "currentId": format!("ow-a2-{c}"),
                            "messages": {
                                format!("ow-u1-{c}"): {
                                    "id": format!("ow-u1-{c}"),
                                    "parentId": null,
                                    "childrenIds": [format!("ow-a1-{c}"), format!("ow-a2-{c}"), format!("ow-a3-{c}")],
                                    "role": "user",
                                    "content": format!("owui_scale_c{c}_u1 {filler}"),
                                    "timestamp": base_ts + 1
                                },
                                format!("ow-a1-{c}"): {
                                    "id": format!("ow-a1-{c}"),
                                    "parentId": format!("ow-u1-{c}"),
                                    "childrenIds": [],
                                    "role": "assistant",
                                    "content": format!("owui_scale_c{c}_a1 {filler}"),
                                    "timestamp": base_ts + 4
                                },
                                format!("ow-a2-{c}"): {
                                    "id": format!("ow-a2-{c}"),
                                    "parentId": format!("ow-u1-{c}"),
                                    "childrenIds": [],
                                    "role": "assistant",
                                    "content": format!("owui_scale_c{c}_a2 {filler}"),
                                    "reasoning": format!("OWUI reason {c}"),
                                    "timestamp": base_ts + 2
                                },
                                format!("ow-a3-{c}"): {
                                    "id": format!("ow-a3-{c}"),
                                    "parentId": format!("ow-u1-{c}"),
                                    "childrenIds": [],
                                    "role": "assistant",
                                    "content": format!("owui_scale_c{c}_a3 {filler}"),
                                    "timestamp": base_ts + 3
                                }
                            }
                        }
                    }
                }),
            )
            .unwrap();
        }
        w.write_all(b"]").unwrap();
        w.flush().unwrap();
        drop(w);

        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_len > 2 * 1024 * 1024,
            "expected >2 MiB Open WebUI fixture, got {file_len} bytes"
        );

        let store = mem_store();
        let report = store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap();
        assert_eq!(report.format, ImportSourceFormat::OpenWebUi);
        assert_eq!(report.conversations_imported, conv_count as u64);
        assert_eq!(report.messages_imported, (conv_count * 4) as u64);
        assert_eq!(report.skipped, 0);

        let (hits, _) = store.search_messages("owui_scale_c149_a2", 5).unwrap();
        assert_eq!(hits.len(), 1);
        let tree = store.load_tree(hits[0].conversation_id).unwrap();
        let active = tree.current_active_path();
        assert_eq!(active.len(), 2);
        assert!(active[1].content.contains("owui_scale_c149_a2"));
        assert_eq!(active[1].reasoning.as_deref(), Some("OWUI reason 149"));
        let (idx, total, _) = tree.siblings(active[1].id);
        assert_eq!((idx, total), (1, 3));
    }

    // 5. Shale JSON multi-megabyte bulk array (150 conversations x 4 messages = 600 messages, >2 MiB)
    {
        let path = dir.path().join("shale_large.json");
        let mut w = BufWriter::new(std::fs::File::create(&path).unwrap());
        let conv_count = 150usize;
        let t0 = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap();
        w.write_all(b"[").unwrap();
        for c in 0..conv_count {
            if c > 0 {
                w.write_all(b",").unwrap();
            }
            let mut conv = Conversation::new(format!("Shale Bulk {c}"));
            conv.created_at = t0 + Duration::seconds(c as i64 * 10);
            conv.updated_at = conv.created_at + Duration::seconds(4);
            let conv_id = conv.id;
            let mut tree = ConversationTree::new(conv);
            let mut parent = None;
            for m in 0..4usize {
                let mut msg = if m % 2 == 0 {
                    Message::user(conv_id, parent, format!("shale_scale_c{c}_m{m} {filler}"))
                } else {
                    Message::assistant(
                        conv_id,
                        parent,
                        ProviderKind::OpenAi,
                        "gpt-4.1",
                        format!("shale_scale_c{c}_m{m} {filler}"),
                        MessageStatus::Complete,
                    )
                };
                msg.created_at = t0 + Duration::seconds(c as i64 * 10 + m as i64);
                parent = Some(tree.insert_message(msg).unwrap());
            }
            let exported = export_conversation_json(&tree).unwrap();
            w.write_all(exported.as_bytes()).unwrap();
        }
        w.write_all(b"]").unwrap();
        w.flush().unwrap();
        drop(w);

        let file_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_len > 2 * 1024 * 1024,
            "expected >2 MiB Shale JSON fixture, got {file_len} bytes"
        );

        let store = mem_store();
        let report = store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap();
        assert_eq!(report.format, ImportSourceFormat::ShaleJson);
        assert_eq!(report.conversations_imported, conv_count as u64);
        assert_eq!(report.messages_imported, (conv_count * 4) as u64);
        assert_eq!(report.skipped, 0);

        let (hits, _) = store.search_messages("shale_scale_c149_m3", 5).unwrap();
        assert_eq!(hits.len(), 1);
        let tree = store.load_tree(hits[0].conversation_id).unwrap();
        assert_eq!(tree.conversation().title, "Shale Bulk 149");
        assert_eq!(tree.len(), 4);
    }
}

#[test]
fn streaming_atomic_rollback_on_max_messages_truncation_depth_and_utf8() {
    let dir = tempdir().unwrap();

    // Build 100 Claude conversations x 4 messages = 400 messages.
    let build_claude_array = |count: usize, pad: &str| -> Vec<u8> {
        let items: Vec<_> = (0..count)
            .map(|c| {
                json!({
                    "uuid": format!("rb-conv-{c}"),
                    "name": format!("Rollback Chat {c}"),
                    "chat_messages": [
                        { "uuid": format!("rb-m-{c}-0"), "sender": "human", "text": format!("rollback_tok_{c}_0 {pad}") },
                        { "uuid": format!("rb-m-{c}-1"), "sender": "assistant", "text": format!("rollback_tok_{c}_1 {pad}") },
                        { "uuid": format!("rb-m-{c}-2"), "sender": "human", "text": format!("rollback_tok_{c}_2 {pad}") },
                        { "uuid": format!("rb-m-{c}-3"), "sender": "assistant", "text": format!("rollback_tok_{c}_3 {pad}") }
                    ]
                })
            })
            .collect();
        serde_json::to_vec(&items).unwrap()
    };

    // 1. Exceeding max_messages mid-stream rolls back all prior inserts atomically.
    {
        let payload = build_claude_array(100, "hello");
        let path = dir.path().join("rollback_max_msgs.json");
        std::fs::write(&path, &payload).unwrap();

        let store = mem_store();
        let err = store
            .import_auto_path(
                &path,
                ImportOptions {
                    max_messages: 320,
                    ..ImportOptions::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::Import(msg) if msg.contains("message count")));
        assert!(store.list_conversations().unwrap().is_empty());
        let (hits, _) = store.search_messages("rollback_tok_0_0", 5).unwrap();
        assert!(hits.is_empty());
    }

    // 2. Truncated JSON mid-stream rolls back cleanly.
    {
        let mut payload = build_claude_array(100, "hello");
        payload.truncate(payload.len() - 40);
        let path = dir.path().join("rollback_truncated.json");
        std::fs::write(&path, &payload).unwrap();

        let store = mem_store();
        let err = store
            .import_auto_path(
                &path,
                ImportOptions {
                    format_override: Some(ImportSourceFormat::Claude),
                    ..ImportOptions::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::Import(_)));
        assert!(store.list_conversations().unwrap().is_empty());
        let (hits, _) = store.search_messages("rollback_tok_0_0", 5).unwrap();
        assert!(hits.is_empty());
    }

    // 3. Invalid UTF-8 located beyond FORMAT_SNIFF_PREFIX_BYTES (256 KiB) is rejected
    //    cleanly during streaming and rolls back any prior inserts.
    {
        let pad = "a".repeat(1200);
        let mut payload = build_claude_array(80, &pad);
        assert!(payload.len() > FORMAT_SNIFF_PREFIX_BYTES);
        let idx = payload.len() - 25;
        payload[idx] = 0xFF;
        let path = dir.path().join("rollback_bad_utf8.json");
        std::fs::write(&path, &payload).unwrap();

        let store = mem_store();
        let err = store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap_err();
        assert!(matches!(err, StoreError::Import(msg) if msg.contains("UTF-8")));
        assert!(store.list_conversations().unwrap().is_empty());
    }

    // 4. Excessive JSON nesting depth beyond the sniff prefix is rejected and rolled back.
    {
        let pad = "a".repeat(1200);
        let mut payload = build_claude_array(80, &pad);
        payload.pop();
        payload.extend_from_slice(b",{\"uuid\":\"deep\",\"chat_messages\":[],\"extra\":");
        for _ in 0..24 {
            payload.extend_from_slice(b"{\"a\":");
        }
        payload.push(b'1');
        payload.extend(std::iter::repeat_n(b'}', 24));
        payload.extend_from_slice(b"}]");
        let path = dir.path().join("rollback_depth.json");
        std::fs::write(&path, &payload).unwrap();

        let store = mem_store();
        let err = store
            .import_auto_path(
                &path,
                ImportOptions {
                    max_json_depth: 16,
                    ..ImportOptions::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::Import(msg) if msg.contains("nesting depth")));
        assert!(store.list_conversations().unwrap().is_empty());
    }
}

/// Regression test for atomic publication:
/// 1. With a `BEFORE DELETE` trigger that aborts any `DELETE FROM conversations`,
///    feeding 65 one-message conversations against a 64-message limit must still
///    roll back cleanly to zero rows (no compensating deletes).
/// 2. A concurrent WAL reader inspecting the database mid-stream while the
///    import is actively inserting rows must see zero uncommitted rows.
#[test]
fn streaming_import_is_atomic_with_before_delete_trigger_and_hides_uncommitted_rows_from_readers() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("atomic.db");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();

    // Install a BEFORE DELETE trigger that aborts any DELETE on conversations.
    let observer = Connection::open(&db_path).unwrap();
    observer
        .execute_batch(
            "CREATE TRIGGER abort_conv_delete BEFORE DELETE ON conversations
             BEGIN
                 SELECT RAISE(ABORT, 'delete forbidden during rollback');
             END;",
        )
        .unwrap();

    let count_rows = |conn: &Connection| -> (i64, i64) {
        let convs: i64 = conn
            .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))
            .unwrap();
        let msgs: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        (convs, msgs)
    };

    // Build 65 one-message Claude conversations.
    let build_one_msg_convs = |pad: &str| -> Vec<u8> {
        let items: Vec<_> = (0..65usize)
            .map(|c| {
                json!({
                    "uuid": format!("atomic-conv-{c}"),
                    "name": format!("Atomic Chat {c}"),
                    "chat_messages": [
                        {
                            "uuid": format!("atomic-msg-{c}"),
                            "sender": "human",
                            "text": format!("atomic_token_{c} {pad}")
                        }
                    ]
                })
            })
            .collect();
        serde_json::to_vec(&items).unwrap()
    };

    let opts = ImportOptions {
        max_messages: 64,
        ..ImportOptions::default()
    };

    // Case A: Compact 65 one-message conversations across slice, reader, and file.
    let compact = build_one_msg_convs("short");
    let compact_path = dir.path().join("compact_65.json");
    std::fs::write(&compact_path, &compact).unwrap();

    for err in [
        store
            .import_auto(compact.as_slice(), opts.clone())
            .unwrap_err(),
        store
            .import_auto_reader(Cursor::new(compact.as_slice()), opts.clone())
            .unwrap_err(),
        store
            .import_auto_path(&compact_path, opts.clone())
            .unwrap_err(),
    ] {
        assert!(
            matches!(err, StoreError::Import(ref msg) if msg.contains("message count")),
            "unexpected error: {err:?}"
        );
        assert_eq!(count_rows(&observer), (0, 0));
        assert!(store.list_conversations().unwrap().is_empty());
    }

    // Case B: Padded 65 one-message conversations (~650 KiB > sniff + BufReader)
    // with a reader wrapper that queries the separate WAL observer connection
    // mid-stream after >40 conversations have been fed and right before the 65th.
    struct MidStreamObserverReader {
        data: Vec<u8>,
        pos: usize,
        db_path: PathBuf,
        mid_stream_checks: usize,
        observed_partial_rows: bool,
    }

    impl Read for MidStreamObserverReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            // Once past the 256 KiB sniff window + first ~40 conversations,
            // inspect the database from an independent WAL reader connection.
            if self.pos >= 450 * 1024 {
                let conn = Connection::open(&self.db_path).map_err(std::io::Error::other)?;
                let convs: i64 = conn
                    .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))
                    .map_err(std::io::Error::other)?;
                let msgs: i64 = conn
                    .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
                    .map_err(std::io::Error::other)?;
                self.mid_stream_checks += 1;
                if convs != 0 || msgs != 0 {
                    self.observed_partial_rows = true;
                }
            }
            let step = buf.len().min(16 * 1024).min(self.data.len() - self.pos);
            buf[..step].copy_from_slice(&self.data[self.pos..self.pos + step]);
            self.pos += step;
            Ok(step)
        }
    }

    let padded = build_one_msg_convs(&"x".repeat(10 * 1024));
    assert!(padded.len() > 600 * 1024);
    let mut reader = MidStreamObserverReader {
        data: padded,
        pos: 0,
        db_path,
        mid_stream_checks: 0,
        observed_partial_rows: false,
    };

    let err = store.import_auto_reader(&mut reader, opts).unwrap_err();
    assert!(matches!(err, StoreError::Import(msg) if msg.contains("message count")));
    assert!(
        reader.mid_stream_checks > 0,
        "expected concurrent WAL observer to run mid-stream"
    );
    assert!(
        !reader.observed_partial_rows,
        "concurrent WAL reader must never observe uncommitted rows mid-import"
    );
    assert_eq!(count_rows(&observer), (0, 0));
    assert!(store.list_conversations().unwrap().is_empty());
}

/// Regression test for per-entry decoding isolation in bulk Shale JSON arrays:
/// - Schema/type errors inside individual array elements (e.g., `{"conversation":null}`,
///   malformed nested fields, wrong format, future version, non-object elements) must
///   skip only the invalid entry and retain valid neighbors.
/// - Invalid JSON syntax anywhere in the array must still fail the entire import and
///   roll back atomically.
#[test]
fn shale_json_bulk_array_isolates_schema_errors_per_entry_and_rejects_invalid_json_syntax() {
    let (_, j1) = sample_shale_tree_and_json();
    let (_, j2) = sample_shale_tree_and_json();
    let v1: serde_json::Value = serde_json::from_str(&j1).unwrap();
    let v2: serde_json::Value = serde_json::from_str(&j2).unwrap();

    // 1. Exact review case: [valid1, {"conversation": null}, valid2]
    let null_conv_bulk = serde_json::to_string(&json!([v1, { "conversation": null }, v2])).unwrap();
    let dir = tempdir().unwrap();
    let null_conv_path = dir.path().join("shale_null_conv.json");
    std::fs::write(&null_conv_path, &null_conv_bulk).unwrap();

    for report in [
        mem_store()
            .import_auto(null_conv_bulk.as_bytes(), ImportOptions::default())
            .unwrap(),
        mem_store()
            .import_auto_reader(
                Cursor::new(null_conv_bulk.as_bytes()),
                ImportOptions::default(),
            )
            .unwrap(),
        mem_store()
            .import_auto_path(&null_conv_path, ImportOptions::default())
            .unwrap(),
    ] {
        assert_eq!(report.format, ImportSourceFormat::ShaleJson);
        assert_eq!(report.conversations_imported, 2);
        assert_eq!(report.messages_imported, 6);
        assert_eq!(report.skipped, 1);
        assert_eq!(report.warnings.len(), 1);
    }

    // 2. Diverse schema/type/version errors alongside valid neighbors.
    let mut future = v1.clone();
    future["version"] = json!(99);
    let wrong_format = json!({
        "format": "other.app",
        "version": 1,
        "conversation": {},
        "messages": []
    });
    let bad_conv_field = json!({
        "format": "shale.conversation.json",
        "version": 1,
        "conversation": { "id": "not-a-valid-uuid" },
        "messages": []
    });
    let bad_messages_type = json!({
        "format": "shale.conversation.json",
        "version": 1,
        "conversation": v1["conversation"].clone(),
        "messages": "not-an-array"
    });

    let mixed_bulk = serde_json::to_string(&json!([
        v1,
        { "conversation": null },
        future,
        42,
        null,
        [],
        wrong_format,
        bad_conv_field,
        bad_messages_type,
        v2
    ]))
    .unwrap();
    let store = mem_store();
    let report = store
        .import_auto_reader(Cursor::new(mixed_bulk.as_bytes()), ImportOptions::default())
        .unwrap();
    assert_eq!(report.format, ImportSourceFormat::ShaleJson);
    assert_eq!(report.conversations_imported, 2);
    assert_eq!(report.messages_imported, 6);
    assert_eq!(report.skipped, 8);
    assert_eq!(report.warnings.len(), 8);

    // 3. Invalid JSON syntax inside bulk array must still fail the entire import
    //    and leave zero persisted conversations.
    let syntax_cases = [
        format!("[{j1}, {{\"conversation\": }}, {j2}]"),
        format!("[{j1}, {{\"conversation\": null}}"),
        format!("[{j1}, {j2},]"),
        format!("[{j1}] trailing_garbage"),
    ];
    let override_opts = ImportOptions {
        format_override: Some(ImportSourceFormat::ShaleJson),
        ..ImportOptions::default()
    };
    for bad_json in &syntax_cases {
        let s_slice = mem_store();
        assert!(
            matches!(
                s_slice.import_auto(bad_json.as_bytes(), override_opts.clone()),
                Err(StoreError::Import(_))
            ),
            "expected Import error for slice syntax case: {bad_json}"
        );
        assert!(s_slice.list_conversations().unwrap().is_empty());

        let s_reader = mem_store();
        assert!(
            matches!(
                s_reader
                    .import_auto_reader(Cursor::new(bad_json.as_bytes()), override_opts.clone()),
                Err(StoreError::Import(_))
            ),
            "expected Import error for reader syntax case: {bad_json}"
        );
        assert!(s_reader.list_conversations().unwrap().is_empty());
    }
}

/// Regression test for sniff-boundary parity across slice, reader, and file:
/// leading whitespace pushing the opening `[` to the end of the 256 KiB sniff
/// window (e.g., 262,147 leading spaces before a Claude array) must refill the
/// sniff buffer after trimming whitespace while retaining the global `max_bytes`
/// limit.
#[test]
fn sniff_boundary_parity_across_slice_reader_and_file_with_leading_whitespace() {
    let dir = tempdir().unwrap();

    // Small Claude array (<= 256 KiB) and large Claude array (> 256 KiB).
    let small_claude = claude_sample();
    let pad = "p".repeat(16 * 1024);
    let large_claude_items: Vec<_> = (0..20usize)
        .map(|i| {
            json!({
                "uuid": format!("sniff-large-conv-{i}"),
                "name": format!("Sniff Large {i}"),
                "chat_messages": [
                    {
                        "uuid": format!("sniff-large-m-{i}"),
                        "sender": "human",
                        "text": format!("sniff_large_tok_{i} {pad}")
                    }
                ]
            })
        })
        .collect();
    let large_claude = serde_json::to_string(&large_claude_items).unwrap();
    assert!(large_claude.len() > FORMAT_SNIFF_PREFIX_BYTES);

    let boundary_cases: &[(&str, bool, usize, &str, u64, u64)] = &[
        // Exact boundary from review: 262,147 spaces (`256 KiB + 3`) + small Claude array.
        (
            "ws_262147_small",
            false,
            FORMAT_SNIFF_PREFIX_BYTES + 3,
            &small_claude,
            2,
            4,
        ),
        // 262,147 spaces + large (>256 KiB) Claude array.
        (
            "ws_262147_large",
            false,
            FORMAT_SNIFF_PREFIX_BYTES + 3,
            &large_claude,
            20,
            20,
        ),
        // 262,143 spaces (`256 KiB - 1`): initial 256 KiB + 1 read stops right after `[{`.
        (
            "ws_262143_small",
            false,
            FORMAT_SNIFF_PREFIX_BYTES - 1,
            &small_claude,
            2,
            4,
        ),
        // 262,144 spaces (exact 256 KiB): initial read has only `[`.
        (
            "ws_262144_small",
            false,
            FORMAT_SNIFF_PREFIX_BYTES,
            &small_claude,
            2,
            4,
        ),
        // UTF-8 BOM + 262,147 spaces + small Claude array.
        (
            "bom_ws_262147_small",
            true,
            FORMAT_SNIFF_PREFIX_BYTES + 3,
            &small_claude,
            2,
            4,
        ),
    ];

    for &(label, with_bom, leading_spaces, body, expected_convs, expected_msgs) in boundary_cases {
        let mut payload = Vec::with_capacity(leading_spaces + body.len() + 3);
        if with_bom {
            payload.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        }
        payload.resize(payload.len() + leading_spaces, b' ');
        payload.extend_from_slice(body.as_bytes());

        let file_path = dir.path().join(format!("{label}.json"));
        std::fs::write(&file_path, &payload).unwrap();

        let s_slice = mem_store();
        let rep_slice = s_slice
            .import_auto(payload.as_slice(), ImportOptions::default())
            .unwrap_or_else(|e| panic!("{label} slice failed: {e:?}"));

        let s_reader = mem_store();
        let rep_reader = s_reader
            .import_auto_reader(Cursor::new(payload.as_slice()), ImportOptions::default())
            .unwrap_or_else(|e| panic!("{label} reader failed: {e:?}"));

        let s_file = mem_store();
        let rep_file = s_file
            .import_auto_path(&file_path, ImportOptions::default())
            .unwrap_or_else(|e| panic!("{label} file failed: {e:?}"));

        assert_eq!(rep_slice.format, ImportSourceFormat::Claude, "{label}");
        assert_eq!(rep_slice.conversations_imported, expected_convs, "{label}");
        assert_eq!(rep_slice.messages_imported, expected_msgs, "{label}");
        assert_eq!(rep_reader, rep_slice, "{label} reader vs slice parity");
        assert_eq!(rep_file, rep_slice, "{label} file vs slice parity");
    }

    // Global `max_bytes` must still include leading whitespace across slice, reader, and file.
    {
        let mut payload = vec![b' '; FORMAT_SNIFF_PREFIX_BYTES + 3];
        payload.extend_from_slice(small_claude.as_bytes());
        let file_path = dir.path().join("ws_exceeds_max_bytes.json");
        std::fs::write(&file_path, &payload).unwrap();

        // Limit allows all leading spaces + opening `[` + 16 bytes, but not the full payload.
        let tight = ImportOptions {
            max_bytes: FORMAT_SNIFF_PREFIX_BYTES + 3 + 16,
            ..ImportOptions::default()
        };

        for err in [
            mem_store()
                .import_auto(payload.as_slice(), tight.clone())
                .unwrap_err(),
            mem_store()
                .import_auto_reader(Cursor::new(payload.as_slice()), tight.clone())
                .unwrap_err(),
            mem_store().import_auto_path(&file_path, tight).unwrap_err(),
        ] {
            assert!(
                matches!(err, StoreError::Import(ref msg) if msg.contains("exceeds maximum")),
                "expected max_bytes error, got {err:?}"
            );
        }
    }

    // Leading whitespace exceeding the sniff window with EOF (empty payload) fails cleanly
    // with exact parity across slice, reader, and file.
    {
        let spaces_only = vec![b' '; FORMAT_SNIFF_PREFIX_BYTES + 3];
        let file_path = dir.path().join("spaces_only_262147.json");
        std::fs::write(&file_path, &spaces_only).unwrap();

        for err in [
            mem_store()
                .import_auto(spaces_only.as_slice(), ImportOptions::default())
                .unwrap_err(),
            mem_store()
                .import_auto_reader(
                    Cursor::new(spaces_only.as_slice()),
                    ImportOptions::default(),
                )
                .unwrap_err(),
            mem_store()
                .import_auto_path(&file_path, ImportOptions::default())
                .unwrap_err(),
        ] {
            assert!(
                matches!(err, StoreError::Import(ref msg) if msg.contains("empty")),
                "expected empty-input error, got {err:?}"
            );
        }
    }
}
