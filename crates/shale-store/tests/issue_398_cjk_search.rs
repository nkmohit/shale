//! Conversation search over scripts written without spaces between words (#398).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use rusqlite::{Connection, params};
use shale_core::{Conversation, Message, MessageStatus, ProviderKind};
use shale_store::{MemorySecretStore, SNIPPET_CLOSE, SNIPPET_OPEN, Store, migrations};
use tempfile::tempdir;

const MIXED: &str = "我喜欢用Rust编程，日本語の文章も検索したい";

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

/// Returns the snippets of all hits for `query`.
fn snippets(store: &Store, query: &str) -> Vec<String> {
    let (hits, _) = store.search_messages(query, 10).unwrap();
    hits.into_iter().map(|h| h.snippet).collect()
}

#[test]
fn finds_and_highlights_words_inside_unspaced_text() {
    let store = mem_store();
    let conv = Conversation::new("CJK");
    store.create_conversation(&conv).unwrap();
    store
        .insert_messages(&[
            Message::user(conv.id, None, MIXED),
            Message::user(conv.id, None, "An unrelated English message"),
        ])
        .unwrap();

    for query in [
        "编程",
        "我喜欢用",
        "Rust",
        "日本語",
        "検索",
        "语",
        "語",
        "用Rust编",
    ] {
        let found = snippets(&store, query);
        if query == "语" {
            // Simplified form: only the traditional/Japanese `語` is present.
            assert!(found.is_empty(), "{query}: {found:?}");
            continue;
        }
        assert_eq!(found.len(), 1, "{query}");
        let marked = format!("{SNIPPET_OPEN}{query}{SNIPPET_CLOSE}");
        assert!(found[0].contains(&marked), "{query}: {}", found[0]);
    }

    // Terms are still ANDed, and phrases and prefixes keep working.
    for query in ["検索 rust", "\"日本語の文章\"", "编*", "rus*"] {
        assert_eq!(snippets(&store, query).len(), 1, "{query}");
    }
    // Characters that are present but not adjacent, and a missing AND term.
    for query in ["编用", "编程 Python"] {
        assert!(snippets(&store, query).is_empty(), "{query}");
    }
}

#[test]
fn finds_words_in_other_unspaced_and_agglutinating_scripts() {
    let store = mem_store();
    let conv = Conversation::new("Scripts");
    store.create_conversation(&conv).unwrap();
    for (text, query) in [
        ("ฉันชอบเรียนภาษาไทยทุกวัน", "ภาษา"),
        ("저는 한국어를 공부합니다", "한국어"),
        ("ﾃﾞｰﾀﾍﾞｰｽを検査する", "ﾍﾞｰｽ"),
        ("古い字𠮷野家です", "𠮷野"),
    ] {
        store
            .insert_messages(&[Message::user(conv.id, None, text)])
            .unwrap();
        assert_eq!(snippets(&store, query).len(), 1, "{query}");
    }
}

#[test]
fn long_pasted_text_still_finds_its_message() {
    let store = mem_store();
    let conv = Conversation::new("Paste");
    store.create_conversation(&conv).unwrap();
    let text = MIXED.repeat(20);
    store
        .insert_messages(&[
            Message::user(conv.id, None, text.clone()),
            Message::user(conv.id, None, MIXED),
        ])
        .unwrap();
    // Only the first 64 characters are used, whether or not they are quoted.
    assert_eq!(snippets(&store, &text).len(), 1);
    assert_eq!(snippets(&store, &format!("\"{text}\"")).len(), 1);
}

#[test]
fn edits_and_deletes_keep_the_index_in_sync() {
    let store = mem_store();
    let conv = Conversation::new("Sync");
    store.create_conversation(&conv).unwrap();
    let msg = Message::user(conv.id, None, MIXED);
    let id = msg.id;
    store.insert_messages(&[msg]).unwrap();

    store
        .update_message_content(id, "今天天气很好", None)
        .unwrap();
    assert!(snippets(&store, "编程").is_empty());
    assert_eq!(snippets(&store, "天气").len(), 1);

    store.delete_conversation(conv.id).unwrap();
    assert!(snippets(&store, "天气").is_empty());
}

/// Runs the background re-index to its end and returns the rewritten row count.
fn finish_reindex(store: &Store) -> usize {
    let mut updated = 0;
    loop {
        let batch = store.reindex_unspaced_text_batch().unwrap();
        updated += batch.updated;
        if batch.finished {
            return updated;
        }
    }
}

#[test]
fn v8_database_is_reindexed_in_the_background() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("upgrade-v8.db");
    let conv = Conversation::new("Upgrade");
    let cjk = Message::user(conv.id, None, MIXED);
    let english = Message::user(conv.id, None, "Borrowing keeps programs safe");
    let streaming = Message::assistant(
        conv.id,
        Some(cjk.id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "正在生成的回答",
        MessageStatus::Streaming,
    );

    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version    INTEGER PRIMARY KEY NOT NULL,
                name       TEXT NOT NULL,
                applied_at INTEGER NOT NULL
            );",
        )
        .unwrap();
        for m in migrations::MIGRATIONS.iter().filter(|m| m.version <= 8) {
            conn.execute_batch(m.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 0)",
                params![m.version, m.name],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO conversations (id, title, created_at, updated_at) VALUES (?1, ?2, 0, 0)",
            params![conv.id.to_string(), conv.title],
        )
        .unwrap();
        for m in [&cjk, &english, &streaming] {
            conn.execute(
                "INSERT INTO messages (id, conversation_id, role, content, status_json, status, created_at)
                 VALUES (?1, ?2, 'user', ?3, ?4, json_extract(?4, '$.status'), 0)",
                params![
                    m.id.to_string(),
                    conv.id.to_string(),
                    m.content,
                    serde_json::to_string(&m.status).unwrap(),
                ],
            )
            .unwrap();
        }
    }

    {
        // Opening leaves the old rows alone, so it stays fast. Search still works
        // for other text, and new messages are found right away.
        let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
        assert!(snippets(&store, "编程").is_empty());
        assert_eq!(snippets(&store, "borrow").len(), 1);
        store
            .insert_messages(&[Message::user(conv.id, None, "今天天气很好")])
            .unwrap();
        assert_eq!(snippets(&store, "天气").len(), 1);
    }

    // Only the first open has rows left to convert, and only the old Chinese one.
    for expected_updates in [1, 0] {
        let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
        assert_eq!(
            store.schema_version().unwrap(),
            migrations::latest_version()
        );
        assert_eq!(finish_reindex(&store), expected_updates);
        for query in ["编程", "Rust", "検索", "borrow"] {
            assert_eq!(snippets(&store, query).len(), 1, "{query}");
        }
        // In-progress rows stay unindexed until they are finalized.
        assert!(snippets(&store, "回答").is_empty());
        // Stored message text is untouched.
        assert_eq!(store.get_message(cjk.id).unwrap().content, MIXED);
    }
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(store.recover_interrupted_messages().unwrap(), 1);
    assert_eq!(snippets(&store, "回答").len(), 1);
}

#[test]
fn interrupted_reindex_resumes_where_it_stopped() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("resume.db");
    let open = || Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    let conv = Conversation::new("Resume");
    // More than one batch of rows.
    let mut messages: Vec<Message> = (0..1_200)
        .map(|i| Message::user(conv.id, None, format!("第{i}条编程")))
        .collect();
    // The oldest message is converted last. Version 8 found its words, because they
    // are separated by a space.
    messages.insert(0, Message::user(conv.id, None, "한국어 공부"));
    {
        let store = open();
        store.create_conversation(&conv).unwrap();
        store.insert_messages(&messages).unwrap();
        // A fresh database has nothing to convert.
        assert!(store.reindex_unspaced_text_batch().unwrap().finished);
        assert_eq!(store.search_reindex_progress().unwrap(), None);
    }
    {
        // Put the index back into the state that version 8 left behind.
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "UPDATE messages_fts SET content =
                 (SELECT content FROM messages WHERE seq = messages_fts.rowid);
             INSERT INTO app_settings (key, value)
             SELECT 'search.unspaced_reindex_before', MAX(seq) + 1 FROM messages;",
        )
        .unwrap();
    }

    let first = {
        let store = open();
        assert_eq!(store.search_reindex_progress().unwrap(), Some(0));
        let batch = store.reindex_unspaced_text_batch().unwrap();
        assert!(!batch.finished);
        assert!(batch.updated > 0 && batch.updated < messages.len());
        // Newest first.
        assert_eq!(snippets(&store, "\"第1199条\"").len(), 1);
        assert!(snippets(&store, "\"第0条\"").is_empty());
        assert_eq!(snippets(&store, "한국어").len(), 1);
        batch.updated
    };

    // Changes made between batches keep the index in sync.
    let store = open();
    let progress = store.search_reindex_progress().unwrap();
    assert!(matches!(progress, Some(1..=99)), "{progress:?}");
    store
        .update_message_content(messages[1].id, "今天天气很好", None)
        .unwrap();
    assert_eq!(first + finish_reindex(&store), messages.len() - 1);
    assert_eq!(store.search_reindex_progress().unwrap(), None);
    assert_eq!(snippets(&store, "한국어").len(), 1);
    assert_eq!(snippets(&store, "\"第1条\"").len(), 1);
    assert!(snippets(&store, "\"第0条\"").is_empty());
    assert_eq!(snippets(&store, "天气").len(), 1);
    assert!(store.reindex_unspaced_text_batch().unwrap().finished);
}

/// Run with `--release -- --ignored --nocapture`, like the English 100k test.
#[test]
#[ignore = "100k-message latency measurement; run manually in release mode"]
fn cjk_search_latency_100k_messages() {
    // Same shape as the English test: 14 words per message from a 44 word list.
    const WORDS: &[&str] = &[
        "我们",
        "可以",
        "使用",
        "数据",
        "查询",
        "编程",
        "语言",
        "系统",
        "性能",
        "测试",
        "消息",
        "搜索",
        "日本語",
        "検索",
        "Rust",
        "异步",
        "线程",
        "渲染",
        "模型",
        "缓存",
        "网络",
        "服务",
        "文件",
        "目录",
        "窗口",
        "主题",
        "提示",
        "上下文",
        "向量",
        "矩阵",
        "接口",
        "函数",
        "变量",
        "类型",
        "错误",
        "日志",
        "版本",
        "发布",
        "安全",
        "密钥",
        "用户",
        "界面",
        "索引",
        "对话",
    ];
    let store = mem_store();
    let mut state: u64 = 0x54a1_e000_cafe_babe;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        WORDS[(state % WORDS.len() as u64) as usize]
    };
    for _ in 0..2_000 {
        let conv = Conversation::new("CJK bench");
        store.create_conversation(&conv).unwrap();
        let messages: Vec<Message> = (0..50)
            .map(|_| {
                let body: String = (0..14).map(|_| next()).collect();
                Message::user(conv.id, None, body)
            })
            .collect();
        store.insert_messages(&messages).unwrap();
    }

    let queries = ["编程", "数据查询", "検索 Rust", "异步线程", "上下文"];
    let mut times = Vec::new();
    for query in queries.iter().cycle().take(50) {
        let started = std::time::Instant::now();
        assert!(!store.search_messages(query, 50).unwrap().0.is_empty());
        times.push(started.elapsed());
    }
    eprintln!(
        "per query: {:?}",
        queries.iter().zip(&times[5..]).collect::<Vec<_>>()
    );
    times.sort_unstable();
    eprintln!("100k CJK search: p50={:?} p95={:?}", times[25], times[47]);

    let pasted: String = (0..2_000).map(|_| next()).collect();
    let started = std::time::Instant::now();
    store.search_messages(&pasted, 50).unwrap();
    eprintln!(
        "pasted {} chars: {:?}",
        pasted.chars().count(),
        started.elapsed()
    );
}
