#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, Message, MessageStatus, ProviderKind,
};
use shale_store::{MemorySecretStore, SNIPPET_CLOSE, SNIPPET_OPEN, Store};

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

#[test]
fn fts5_search_ranking_snippets_stemming_and_trigger_sync() {
    let store = mem_store();
    let c1 = Conversation::new("Rust Ownership");
    let c2 = Conversation::new("Database Tuning");
    store.create_conversation(&c1).unwrap();
    store.create_conversation(&c2).unwrap();

    let m1 = Message::user(
        c1.id,
        None,
        "Borrowing in Rust prevents data races while running concurrently.",
    );
    let m2 = Message::assistant(
        c1.id,
        Some(m1.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Rust ownership rules make Rust borrowing safe and fast without a garbage collector.",
        MessageStatus::Complete,
    );
    let m3 = Message::user(
        c2.id,
        None,
        "SQLite WAL mode and FTS5 porter stemming speed up full-text queries.",
    );
    let m1_id = m1.id;
    let m3_id = m3.id;
    store.insert_messages(&[m1, m2, m3]).unwrap();

    // Multi-term match + BM25 ranking + snippet highlighting
    let (hits, _elapsed) = store.search_messages("Rust borrowing", 10).unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].conversation_title, "Rust Ownership");
    assert!(hits[0].snippet.contains(SNIPPET_OPEN));
    assert!(hits[0].snippet.contains(SNIPPET_CLOSE));

    // Porter stemming: "run" matches "running"
    let (stem_hits, _) = store.search_messages("run", 10).unwrap();
    assert_eq!(stem_hits.len(), 1);
    assert_eq!(stem_hits[0].message_id, Some(m1_id));

    // Prefix search
    let (prefix_hits, _) = store.search_messages("concurr*", 10).unwrap();
    assert_eq!(prefix_hits.len(), 1);
    assert_eq!(prefix_hits[0].message_id, Some(m1_id));

    // UPDATE trigger sync: old term removed, new term indexed.
    store
        .update_message_content(
            m3_id,
            "Completely replaced text about Vulkan shaders.",
            None,
        )
        .unwrap();
    assert!(store.search_messages("SQLite", 10).unwrap().0.is_empty());
    let (updated_hits, _) = store.search_messages("Vulkan shaders", 10).unwrap();
    assert_eq!(updated_hits.len(), 1);
    assert_eq!(updated_hits[0].message_id, Some(m3_id));

    // DELETE cascade trigger sync: deleting conversation removes FTS rows.
    assert!(store.delete_conversation(c1.id).unwrap());
    assert!(store.search_messages("borrowing", 10).unwrap().0.is_empty());
}

/// Stores `content` as the only message and returns its snippet for `query`, with the
/// highlight markers shown as `[` and `]`.
fn snippet_for(content: &str, query: &str) -> String {
    let store = mem_store();
    let conv = Conversation::new("Snippets");
    store.create_conversation(&conv).unwrap();
    store
        .insert_message(&Message::user(conv.id, None, content))
        .unwrap();
    let (hits, _) = store.search_messages(query, 10).unwrap();
    assert_eq!(hits.len(), 1, "{query:?} must match {content:?}");
    hits[0]
        .snippet
        .replace(SNIPPET_OPEN, "[")
        .replace(SNIPPET_CLOSE, "]")
}

#[test]
fn snippets_highlight_exactly_the_tokens_fts5_matched() {
    // Stemmed matches, far behind the first words of the message.
    let filler = "unrelated ".repeat(30);
    let snippet = snippet_for(
        &format!("{filler}two independent studies confirmed it"),
        "study",
    );
    assert!(snippet.starts_with('…'), "{snippet}");
    assert!(
        snippet.ends_with("two independent [studies] confirmed it"),
        "{snippet}"
    );

    for (content, query, expected) in [
        ("she runs daily", "running", "she [runs] daily"),
        ("one policy, two", "policies", "one [policy], two"),
        // Short terms match whole tokens only, unless a prefix is asked for.
        ("an apple a day", "a", "an apple [a] day"),
        (
            "C++ tips: call clang",
            "c++ tips",
            "[C]++ [tips]: call clang",
        ),
        ("an apple a day", "app*", "an [apple] a day"),
        // Diacritics are folded, and phrases must match as a whole.
        ("Le Café ouvre", "cafe", "Le [Café] ouvre"),
        ("foo then foo-bar", "foo-bar", "foo then [foo-bar]"),
        // The tokenizer ends these words before their last vowel sign.
        ("हिन्दी भाषा में", "भाषा", "हिन्दी [भाषा] में"),
        ("বাংলা ভাষা শেখা", "ভাষা", "বাংলা [ভাষা] শেখা"),
        ("தமிழ் மொழி பேசு", "மொழி", "தமிழ் [மொழி] பேசு"),
        ("อากาศ ดี มาก", "ดี", "อากาศ [ดี] มาก"),
        // Text after a NUL character is indexed and found too.
        ("bin\0ary needle here", "needle", "bin\0ary [needle] here"),
    ] {
        assert_eq!(snippet_for(content, query), expected, "query {query:?}");
    }
}

#[test]
fn snippets_keep_literal_mark_tags_as_text() {
    assert_eq!(
        snippet_for(
            "Use the <mark>tag</mark> element to highlight text",
            "highlight"
        ),
        "Use the <mark>tag</mark> element to [highlight] text"
    );
}

#[test]
fn fts5_never_indexes_attachment_base64_blobs() {
    let store = mem_store();
    let conv = Conversation::new("Image Chat");
    store.create_conversation(&conv).unwrap();

    let mut msg = Message::user(conv.id, None, "Please inspect this diagram.");
    msg.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "diagram.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 1024,
        path: None,
        data_base64: Some("UNIQUEBASE64NEEDLEXYZ987654321".into()),
        blob_sha256: None,
    });
    store.insert_message(&msg).unwrap();

    // Content matches, base64 blob does NOT.
    assert_eq!(store.search_messages("diagram", 10).unwrap().0.len(), 1);
    assert!(
        store
            .search_messages("UNIQUEBASE64NEEDLEXYZ987654321", 10)
            .unwrap()
            .0
            .is_empty()
    );

    // Summary preview also never touches base64 data.
    let summaries = store.list_conversations().unwrap();
    assert_eq!(summaries.len(), 1);
    assert!(
        !summaries[0]
            .preview
            .as_deref()
            .unwrap_or("")
            .contains("UNIQUEBASE64NEEDLEXYZ987654321")
    );
}

#[test]
fn fts5_punctuation_and_operators_never_trigger_syntax_errors() {
    let store = mem_store();
    let conv = Conversation::new("Edge Cases");
    store.create_conversation(&conv).unwrap();
    store
        .insert_message(&Message::user(
            conv.id,
            None,
            "Testing foo-bar, std::vec::Vec, OR, NEAR, and quotes \"hello\".",
        ))
        .unwrap();

    let tricky_queries = [
        "",
        "   ",
        "\"foo\"",
        "\"unbalanced quote",
        "\"\"",
        "a-b",
        "foo-bar",
        "-foo",
        "+foo",
        "^foo",
        "*",
        "***",
        "foo*",
        "foo***",
        "\"foo bar\"*",
        "a:b",
        "content:foo",
        "conversation_id:123",
        "std::vec::Vec",
        "OR",
        "AND",
        "NOT",
        "foo OR bar",
        "NEAR(",
        "NEAR(foo bar, 5)",
        "()",
        "((()))",
        "\"\" \"\"",
        "\0\t\r\n",
        "'; DROP TABLE messages; --",
        "foo\"bar\"baz",
        "café 日本語",
    ];

    for q in tricky_queries {
        let res = store.search_messages(q, 20);
        assert!(res.is_ok(), "query {q:?} failed: {:?}", res.err());
    }

    // Verify hyphenated and colon-separated terms actually match!
    assert_eq!(store.search_messages("foo-bar", 10).unwrap().0.len(), 1);
    assert_eq!(
        store.search_messages("std::vec::Vec", 10).unwrap().0.len(),
        1
    );
    assert_eq!(store.search_messages("OR", 10).unwrap().0.len(), 1);
    assert_eq!(store.search_messages("NEAR(", 10).unwrap().0.len(), 1);
}

#[test]
fn fts5_search_performance_smoke_10k_messages() {
    let store = mem_store();
    let topics = [
        "distributed consensus raft paxos replication log",
        "vulkan compute shader pipeline descriptor memory barrier",
        "sqlite wal checkpoint fts5 inverted index bm25 ranking",
        "rust async tokio futures pin stream cancellation token",
        "typescript react hydration virtual dom reconciliation",
    ];

    for c_idx in 0..200 {
        let conv = Conversation::new(format!("Chat {c_idx}"));
        store.create_conversation(&conv).unwrap();
        let mut msgs = Vec::with_capacity(50);
        for m_idx in 0..50 {
            let topic = topics[(c_idx + m_idx) % topics.len()];
            let content = if c_idx == 137 && m_idx == 25 {
                format!("Rare needle xylophone_quantum_42 in {topic}")
            } else {
                format!("Message {m_idx} in chat {c_idx}: discussing {topic} details.")
            };
            msgs.push(Message::user(conv.id, None, content));
        }
        store.insert_messages(&msgs).unwrap();
    }
    assert_eq!(store.count_messages().unwrap(), 10_000);

    // Rare term search
    let (rare_hits, rare_ms) = store.search_messages("xylophone_quantum_42", 20).unwrap();
    assert_eq!(rare_hits.len(), 1);
    assert!(rare_ms < 50, "rare query took {rare_ms}ms");

    // Common multi-term search matching thousands of rows
    let (common_hits, common_ms) = store.search_messages("sqlite fts5 ranking", 50).unwrap();
    assert_eq!(common_hits.len(), 50);
    assert!(common_ms < 100, "common query took {common_ms}ms");
}

/// `highlight()` takes time in proportion to matches times length, which was seconds for
/// a few long logs. Only the text around the first match may be highlighted.
#[test]
fn fts5_search_stays_fast_when_long_messages_match_often() {
    let store = mem_store();
    let conv = Conversation::new("Logs");
    store.create_conversation(&conv).unwrap();
    let log = |lines: usize| {
        (0..lines)
            .map(|n| format!("12:00:00 worker {n} error: connection to upstream was reset\n"))
            .collect::<String>()
    };
    let common = "error word word word word word word word word word word word word word word \
                  word word word word word "
        .repeat(200);
    let mut late = "nothing to see here ".repeat(50_000);
    late.push_str("finally a xylophone");
    let mut messages: Vec<Message> = (0..3)
        .map(|_| Message::user(conv.id, None, log(5_000)))
        .collect();
    messages.extend((0..47).map(|_| Message::user(conv.id, None, common.as_str())));
    messages.push(Message::user(conv.id, None, late));
    // In unspaced scripts, a query of one character matches all over a text.
    let chinese = "我们的项目的日志里的错误".repeat(1_000);
    messages.extend((0..50).map(|_| Message::user(conv.id, None, chinese.as_str())));
    // A word at the very end, whose characters are all over the text.
    let late_word = format!("{}一致", "这是一个不同的例子，导致结果改变。".repeat(600));
    messages.extend((0..50).map(|_| Message::user(conv.id, None, late_word.as_str())));
    store.insert_messages(&messages).unwrap();

    for (query, expected_hits) in [
        ("一致", 50),
        ("error", 50),
        ("connections", 3),
        ("xylophones", 1),
        ("的", 50),
    ] {
        let mut fastest_ms = u64::MAX;
        for _ in 0..5 {
            let (hits, ms) = store.search_messages(query, 50).unwrap();
            assert_eq!(hits.len(), expected_hits);
            assert!(hits.iter().all(|hit| hit.snippet.contains(SNIPPET_OPEN)));
            fastest_ms = fastest_ms.min(ms);
        }
        eprintln!("long messages, {query:?}: {fastest_ms}ms");
        // Far above the usual time, for slow hosts and debug builds, but below the
        // seconds that highlighting whole messages takes.
        assert!(fastest_ms < 1_000, "{query:?} took {fastest_ms}ms");
    }
}

const FTS5_100K_RELEASE_P50_BUDGET_MS: u64 = 50;
const FTS5_100K_RELEASE_CMD: &str =
    "cargo test --release --locked -p shale-store --test search_fts5 -- --ignored --nocapture";

fn active_build_profile() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}

fn format_100k_latency_budget_failure(
    profile: &str,
    is_debug: bool,
    p50: u64,
    p95: u64,
    max: u64,
) -> String {
    if is_debug {
        format!(
            "100k FTS5 search p50={p50}ms exceeded release budget of <{FTS5_100K_RELEASE_P50_BUDGET_MS}ms \
             (p95={p95}ms, max={max}ms, profile={profile}). \
             This latency budget targets optimized `--release` builds on an idle host \
             (unoptimized debug builds and concurrent host load are not representative). \
             Re-run with: `{FTS5_100K_RELEASE_CMD}`"
        )
    } else {
        format!(
            "100k FTS5 search p50={p50}ms exceeded release budget of <{FTS5_100K_RELEASE_P50_BUDGET_MS}ms \
             (p95={p95}ms, max={max}ms, profile={profile}). \
             Verify on an idle host with: `{FTS5_100K_RELEASE_CMD}`"
        )
    }
}

#[test]
fn fts5_100k_latency_failure_message_documents_release_profile_and_command() {
    let debug_msg = format_100k_latency_budget_failure("debug", true, 68, 148, 175);
    assert!(debug_msg.contains("profile=debug"));
    assert!(debug_msg.contains("p50=68ms"));
    assert!(debug_msg.contains("p95=148ms"));
    assert!(debug_msg.contains("max=175ms"));
    assert!(debug_msg.contains("<50ms"));
    assert!(debug_msg.contains("--release"));
    assert!(debug_msg.contains("idle host"));
    assert!(debug_msg.contains(FTS5_100K_RELEASE_CMD));

    let release_msg = format_100k_latency_budget_failure("release", false, 55, 92, 110);
    assert!(release_msg.contains("profile=release"));
    assert!(release_msg.contains("p50=55ms"));
    assert!(release_msg.contains("p95=92ms"));
    assert!(release_msg.contains("max=110ms"));
    assert!(release_msg.contains("<50ms"));
    assert!(release_msg.contains("idle host"));
    assert!(release_msg.contains(FTS5_100K_RELEASE_CMD));
    assert!(!release_msg.contains("unoptimized debug builds"));
}

/// 100k-message SQLite FTS5 latency benchmark (`p50 < 50ms` release budget).
///
/// Seeds 100,000 messages over a 32-word synthetic vocabulary (plus a rare needle)
/// into an on-disk WAL SQLite database and runs 50 ranked `Store::search_messages`
/// queries.
///
/// Intended performance profile: `--release` on an idle host:
/// ```sh
/// cargo test --release --locked -p shale-store --test search_fts5 -- --ignored --nocapture
/// ```
///
/// Unoptimized debug builds or concurrent compilation/host load can exceed the 50ms
/// release budget without indicating a production regression. Correctness assertions
/// (row count and non-empty search hits) run in every profile, and the 50ms `p50`
/// release threshold is retained. For full CI benchmarks on the realistic corpus, run
/// `cargo run --release -p shale-bench -- ci --fail-on-budget`.
#[test]
#[ignore = "100k-message release latency benchmark; run on an idle host with: cargo test --release --locked -p shale-store --test search_fts5 -- --ignored --nocapture"]
fn fts5_search_latency_100k_messages_under_50ms() {
    let profile = active_build_profile();
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(
        dir.path().join("bench100k.db"),
        Arc::new(MemorySecretStore::new()),
    )
    .unwrap();

    let vocab = [
        "rust", "sqlite", "vulkan", "shader", "tokio", "async", "memory", "kernel", "mutex",
        "channel", "parser", "stream", "token", "branch", "commit", "schema", "index", "query",
        "latency", "frame", "render", "widget", "layout", "theme", "prompt", "context", "vector",
        "matrix", "cache", "buffer", "socket", "header",
    ];
    let mut state: u64 = 0x54a1_e000_cafe_babe;
    let mut next_u64 = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    for c_idx in 0..2_000 {
        let conv = Conversation::new(format!("Bench Chat {c_idx}"));
        store.create_conversation(&conv).unwrap();
        let mut msgs = Vec::with_capacity(50);
        for m_idx in 0..50 {
            let mut body = String::with_capacity(140);
            for w in 0..14 {
                if w > 0 {
                    body.push(' ');
                }
                let word = vocab[(next_u64() as usize) % vocab.len()];
                body.push_str(word);
            }
            if c_idx == 1_234 && m_idx == 33 {
                body.push_str(" rare_obsidian_needle_99");
            }
            msgs.push(Message::user(conv.id, None, body));
        }
        store.insert_messages(&msgs).unwrap();
    }
    assert_eq!(store.count_messages().unwrap(), 100_000);

    // Warmup
    for _ in 0..5 {
        let _ = store.search_messages("sqlite index query", 50).unwrap();
    }

    let queries = [
        "rare_obsidian_needle_99",
        "sqlite index query",
        "vulkan shader frame",
        "rust tokio stream",
        "mutex channel buffer",
    ];
    let mut times = Vec::new();
    for i in 0..50 {
        let q = queries[i % queries.len()];
        let (hits, ms) = store.search_messages(q, 50).unwrap();
        assert!(!hits.is_empty());
        times.push(ms);
    }
    times.sort_unstable();
    let p50 = times[times.len() / 2];
    let p95 = times[(times.len() * 95) / 100];
    let max = *times.last().unwrap();
    eprintln!(
        "100k FTS5 search (profile={profile}, release budget: p50<{FTS5_100K_RELEASE_P50_BUDGET_MS}ms): p50={p50}ms p95={p95}ms max={max}ms"
    );
    assert!(
        p50 < FTS5_100K_RELEASE_P50_BUDGET_MS,
        "{}",
        format_100k_latency_budget_failure(profile, cfg!(debug_assertions), p50, p95, max)
    );
}

#[test]
fn search_filters_apply_before_limit_and_check_full_content() {
    use shale_core::Role;

    let store = mem_store();

    // 60 assistant messages repeating "tokio" heavily so they strictly outrank
    // the single-mention targets in BM25 ordering.
    for i in 0..60 {
        let conv = Conversation::new(format!("Noise {i}"));
        store.create_conversation(&conv).unwrap();
        let noise = Message::assistant(
            conv.id,
            None,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            format!("tokio tokio tokio tokio runtime note {i}"),
            MessageStatus::Complete,
        );
        store.insert_message(&noise).unwrap();
    }

    // Target 1: user message with no code (outranked beyond unfiltered top 50).
    let user_plain_conv = Conversation::new("User Plain");
    store.create_conversation(&user_plain_conv).unwrap();
    let user_plain = Message::user(user_plain_conv.id, None, "tokio question without code");
    let user_plain_id = user_plain.id;
    store.insert_message(&user_plain).unwrap();

    // Target 2: assistant message with a fenced block more than 40 words after "tokio".
    let fenced_conv = Conversation::new("Distant Fenced Code");
    store.create_conversation(&fenced_conv).unwrap();
    let filler = "prose ".repeat(45);
    let fenced_msg = Message::assistant(
        fenced_conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        format!("tokio runtime {filler}\n```rust\nfn main() {{}}\n```"),
        MessageStatus::Complete,
    );
    let fenced_id = fenced_msg.id;
    store.insert_message(&fenced_msg).unwrap();

    // Target 3: user message with inline code after an embedded NUL byte and 45 prose words.
    let user_code_conv = Conversation::new("User Inline Code");
    store.create_conversation(&user_code_conv).unwrap();
    let user_code = Message::user(
        user_code_conv.id,
        None,
        format!("tokio overview\0 {filler}`spawn()`"),
    );
    let user_code_id = user_code.id;
    store.insert_message(&user_code).unwrap();

    // Target 4: system message with code to ensure non-UI roles are filterable too.
    let sys_conv = Conversation::new("System Prompt");
    store.create_conversation(&sys_conv).unwrap();
    let sys_msg = Message::system(sys_conv.id, None, "tokio rules: use `select!`");
    let sys_id = sys_msg.id;
    store.insert_message(&sys_msg).unwrap();

    // Baseline: unfiltered top 50 hits are exclusively the plain assistant noise rows.
    let (unfiltered, _) = store.search_messages("tokio", 50).unwrap();
    assert_eq!(unfiltered.len(), 50);
    assert!(unfiltered.iter().all(|h| h.role == Role::Assistant));
    assert!(unfiltered.iter().all(|h| !h.has_code));
    assert!(
        !unfiltered
            .iter()
            .any(|h| h.message_id == Some(user_plain_id))
    );
    assert!(!unfiltered.iter().any(|h| h.message_id == Some(fenced_id)));
    assert!(
        !unfiltered
            .iter()
            .any(|h| h.message_id == Some(user_code_id))
    );

    // Role filter finds both user messages beyond the unfiltered top 50.
    let (user_hits, _) = store
        .search_messages_filtered("tokio", 50, Some(Role::User), false)
        .unwrap();
    assert_eq!(user_hits.len(), 2);
    assert!(user_hits.iter().all(|h| h.role == Role::User));
    let user_plain_hit = user_hits
        .iter()
        .find(|h| h.message_id == Some(user_plain_id))
        .expect("plain user hit must be returned");
    assert!(!user_plain_hit.has_code);
    let user_code_hit = user_hits
        .iter()
        .find(|h| h.message_id == Some(user_code_id))
        .expect("inline-code user hit must be returned");
    assert!(user_code_hit.has_code);
    assert!(
        !user_code_hit.snippet.contains('`'),
        "code marker must be outside the snippet to prove full-content SQL check: {:?}",
        user_code_hit.snippet
    );

    // has_code filter returns distant fenced, inline-after-NUL, and system code hits.
    let (code_hits, _) = store
        .search_messages_filtered("tokio", 50, None, true)
        .unwrap();
    assert_eq!(code_hits.len(), 3);
    assert!(code_hits.iter().all(|h| h.has_code));
    let fenced_hit = code_hits
        .iter()
        .find(|h| h.message_id == Some(fenced_id))
        .expect("distant fenced code hit must be returned");
    assert!(
        !fenced_hit.snippet.contains('`'),
        "fenced block must be outside the snippet to prove full-content SQL check: {:?}",
        fenced_hit.snippet
    );
    assert!(code_hits.iter().any(|h| h.message_id == Some(user_code_id)));
    assert!(code_hits.iter().any(|h| h.message_id == Some(sys_id)));

    // Combined role + has_code narrows to exact matches for each role.
    let (user_code_only, _) = store
        .search_messages_filtered("tokio", 50, Some(Role::User), true)
        .unwrap();
    assert_eq!(user_code_only.len(), 1);
    assert_eq!(user_code_only[0].message_id, Some(user_code_id));
    assert!(user_code_only[0].has_code);

    let (assistant_code_only, _) = store
        .search_messages_filtered("tokio", 50, Some(Role::Assistant), true)
        .unwrap();
    assert_eq!(assistant_code_only.len(), 1);
    assert_eq!(assistant_code_only[0].message_id, Some(fenced_id));
    assert!(assistant_code_only[0].has_code);

    let (system_only, _) = store
        .search_messages_filtered("tokio", 50, Some(Role::System), true)
        .unwrap();
    assert_eq!(system_only.len(), 1);
    assert_eq!(system_only[0].message_id, Some(sys_id));
    assert!(system_only[0].has_code);

    // Unfiltered query with larger limit also accurately sets has_code per hit.
    let (all_hits, _) = store.search_messages("tokio", 100).unwrap();
    assert_eq!(all_hits.len(), 64);
    assert_eq!(all_hits.iter().filter(|h| h.has_code).count(), 3);
}

#[test]
fn fts5_searches_titles_including_rename_cjk_empty_and_filters() {
    use shale_core::{Role, SearchHitSource};

    let store = mem_store();
    let empty_conv = Conversation::new("Initial Placeholder");
    store.create_conversation(&empty_conv).unwrap();
    store
        .rename_conversation(empty_conv.id, "Quarterly roadmap")
        .unwrap();

    // Old title removed, new title found even with zero messages.
    assert!(
        store
            .search_messages("Placeholder", 10)
            .unwrap()
            .0
            .is_empty()
    );
    let (hits, _) = store.search_messages("roadmap", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].conversation_id, empty_conv.id);
    assert_eq!(hits[0].message_id, None);
    assert_eq!(hits[0].source, SearchHitSource::Title);
    assert!(
        hits[0]
            .snippet
            .contains(&format!("{SNIPPET_OPEN}roadmap{SNIPPET_CLOSE}"))
    );

    // Title hits are excluded when role or has_code SQL filters are active.
    assert!(
        store
            .search_messages_filtered("roadmap", 10, Some(Role::User), false)
            .unwrap()
            .0
            .is_empty()
    );
    assert!(
        store
            .search_messages_filtered("roadmap", 10, None, true)
            .unwrap()
            .0
            .is_empty()
    );

    // CJK titles match unspaced queries.
    let cjk_conv = Conversation::new("季度路线图");
    store.create_conversation(&cjk_conv).unwrap();
    let (cjk_hits, _) = store.search_messages("路线", 10).unwrap();
    assert_eq!(cjk_hits.len(), 1);
    assert_eq!(cjk_hits[0].conversation_id, cjk_conv.id);
    assert_eq!(cjk_hits[0].source, SearchHitSource::Title);

    // Deleting the conversation removes its title from FTS5 immediately.
    assert!(store.delete_conversation(empty_conv.id).unwrap());
    assert!(store.search_messages("roadmap", 10).unwrap().0.is_empty());
}

#[test]
fn fts5_searches_reasoning_tool_calls_and_attachments_without_binary_blobs() {
    use shale_core::{
        SearchHitSource, ToolApprovalState, ToolCallOutput, ToolCallRecord, ToolImage,
        ToolOutputPart, mention::encode_base64,
    };

    let store = mem_store();
    let conv = Conversation::new("Diagnostics");
    store.create_conversation(&conv).unwrap();

    let mut msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        "Check the service logs for auth failures.",
        MessageStatus::Complete,
    );
    msg.reasoning = Some("We should bisect the recent commit range first.".into());

    let mut tc = ToolCallRecord::pending(
        "postgres-mcp",
        "inspect_socket_status",
        serde_json::json!({
            "endpoint": "db.internal:5432",
            "data_base64": "TOOL_ARG_RAW_BASE64_SHOULD_NOT_MATCH"
        }),
    );
    tc.approval = ToolApprovalState::Approved;
    tc.provider_state = Some(serde_json::json!({ "signature": "PROVIDER_REPLAY_SECRET" }));
    tc.output = Some(ToolCallOutput {
        content: "connect failed: ECONNREFUSED on replica".into(),
        is_error: true,
        structured_content: Some(serde_json::json!({ "errno": "ENETUNREACH" })),
        parts: vec![ToolOutputPart::Image(ToolImage {
            mime_type: "image/png".into(),
            width: 1,
            height: 1,
            size_bytes: 4,
            data_base64: "TOOL_OUTPUT_PNG_BASE64_SECRET".into(),
        })],
    });
    msg.tool_calls.push(tc);

    let pdf_b64 = encode_base64(b"%PDF-1.4 PDF_BINARY_SECRET_TOKEN");
    let text_b64 = encode_base64(b"extracted release notes: helios_launch_plan");
    msg.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "architecture-spec.pdf".into(),
        mime_type: "application/pdf".into(),
        kind: AttachmentKind::File,
        size_bytes: 42,
        path: Some("/Users/private/secret_local_folder/architecture-spec.pdf".into()),
        data_base64: Some(pdf_b64.clone()),
        blob_sha256: None,
    });
    msg.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "release-notes.txt".into(),
        mime_type: "text/plain".into(),
        kind: AttachmentKind::TextSnippet,
        size_bytes: 41,
        path: None,
        data_base64: Some(text_b64.clone()),
        blob_sha256: None,
    });
    store.insert_message(&msg).unwrap();

    // Reasoning hit with source attribution and highlight.
    let (hits, _) = store.search_messages("bisect", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message_id, Some(msg.id));
    assert_eq!(hits[0].source, SearchHitSource::Reasoning);
    assert!(
        hits[0]
            .snippet
            .contains(&format!("{SNIPPET_OPEN}bisect{SNIPPET_CLOSE}"))
    );

    // Tool name, arguments, output.content, and output.structured_content all match.
    for needle in [
        "inspect_socket_status",
        "postgres-mcp",
        "db.internal",
        "ECONNREFUSED",
        "ENETUNREACH",
    ] {
        let (hits, _) = store.search_messages(needle, 10).unwrap();
        assert_eq!(hits.len(), 1, "expected tool hit for {needle}");
        assert_eq!(hits[0].message_id, Some(msg.id));
        assert_eq!(hits[0].source, SearchHitSource::ToolOutput);
    }

    // Cross-field AND query matches content + tool output on the same message.
    let (cross_hits, _) = store.search_messages("auth ECONNREFUSED", 10).unwrap();
    assert_eq!(cross_hits.len(), 1);
    assert_eq!(cross_hits[0].message_id, Some(msg.id));

    // Attachment filenames and decoded plain text match.
    for needle in [
        "architecture-spec.pdf",
        "release-notes.txt",
        "helios_launch_plan",
    ] {
        let (hits, _) = store.search_messages(needle, 10).unwrap();
        assert_eq!(hits.len(), 1, "expected attachment hit for {needle}");
        assert_eq!(hits[0].message_id, Some(msg.id));
        assert_eq!(hits[0].source, SearchHitSource::Attachment);
    }

    // Base64 blobs, binary PDF payloads, provider replay state, and local paths are NOT indexed.
    for forbidden in [
        "TOOL_ARG_RAW_BASE64_SHOULD_NOT_MATCH",
        "PROVIDER_REPLAY_SECRET",
        "TOOL_OUTPUT_PNG_BASE64_SECRET",
        "PDF_BINARY_SECRET_TOKEN",
        "secret_local_folder",
        &pdf_b64,
        &text_b64,
    ] {
        assert!(
            store.search_messages(forbidden, 10).unwrap().0.is_empty(),
            "forbidden token {forbidden} must not be indexed"
        );
    }

    // Tool call updates sync immediately for finalized messages.
    let mut updated_tc = msg.tool_calls[0].clone();
    updated_tc.output = Some(ToolCallOutput {
        content: "resolved: ETIMEDOUT cleared".into(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    store
        .update_message_tool_calls(msg.id, &[updated_tc])
        .unwrap();
    assert!(
        store
            .search_messages("ECONNREFUSED", 10)
            .unwrap()
            .0
            .is_empty()
    );
    let (hits, _) = store.search_messages("ETIMEDOUT", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].source, SearchHitSource::ToolOutput);
}

#[test]
fn v25_to_v26_migration_backfills_extended_fields_and_preserves_streaming_deferral() {
    use rusqlite::functions::FunctionFlags;
    use rusqlite::{Connection, params};
    use shale_core::{SearchHitSource, ToolApprovalState, ToolCallOutput, ToolCallRecord};
    use shale_store::migrations;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("upgrade-v25.db");
    let conv = Conversation::new("Legacy Roadmap Title");
    let mut finalized = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4o",
        "Final body text",
        MessageStatus::Complete,
    );
    finalized.reasoning = Some("Hidden legacy_bisect thought".into());
    let mut tc = ToolCallRecord::pending("svc", "check_db", serde_json::json!({ "host": "alpha" }));
    tc.approval = ToolApprovalState::Approved;
    tc.output = Some(ToolCallOutput {
        content: "legacy_econnrefused output".into(),
        is_error: true,
        structured_content: None,
        parts: Vec::new(),
    });
    finalized.tool_calls.push(tc);
    finalized.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "legacy-design.pdf".into(),
        mime_type: "application/pdf".into(),
        kind: AttachmentKind::File,
        size_bytes: 100,
        path: None,
        data_base64: Some("LEGACY_PDF_B64_NEVER_INDEX".into()),
        blob_sha256: None,
    });

    let mut streaming = Message::assistant(
        conv.id,
        Some(finalized.id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "In progress body",
        MessageStatus::Streaming,
    );
    streaming.reasoning = Some("streaming_only_reasoning".into());

    {
        let conn = Connection::open(&db_path).unwrap();
        conn.create_scalar_function(
            "shale_fts_text",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_INNOCUOUS,
            |ctx| ctx.get::<String>(0),
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version    INTEGER PRIMARY KEY NOT NULL,
                name       TEXT NOT NULL,
                applied_at INTEGER NOT NULL
            );",
        )
        .unwrap();
        for m in migrations::MIGRATIONS.iter().filter(|m| m.version <= 25) {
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
        for m in [&finalized, &streaming] {
            conn.execute(
                "INSERT INTO messages (id, conversation_id, parent_id, role, content, reasoning, attachments_json, tool_calls_json, status_json, status, created_at)
                 VALUES (?1, ?2, ?3, 'assistant', ?4, ?5, ?6, ?7, ?8, json_extract(?8, '$.status'), 0)",
                params![
                    m.id.to_string(),
                    conv.id.to_string(),
                    m.parent_id.map(|id| id.to_string()),
                    m.content,
                    m.reasoning,
                    serde_json::to_string(&m.attachments).unwrap(),
                    serde_json::to_string(&m.tool_calls).unwrap(),
                    serde_json::to_string(&m.status).unwrap(),
                ],
            )
            .unwrap();
        }
    }

    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(
        store.schema_version().unwrap(),
        migrations::latest_version()
    );

    assert_eq!(
        store.search_messages("Roadmap", 10).unwrap().0[0].source,
        SearchHitSource::Title
    );
    assert_eq!(
        store.search_messages("legacy_bisect", 10).unwrap().0[0].source,
        SearchHitSource::Reasoning
    );
    assert_eq!(
        store.search_messages("legacy_econnrefused", 10).unwrap().0[0].source,
        SearchHitSource::ToolOutput
    );
    assert_eq!(
        store.search_messages("legacy-design.pdf", 10).unwrap().0[0].source,
        SearchHitSource::Attachment
    );
    assert!(
        store
            .search_messages("LEGACY_PDF_B64_NEVER_INDEX", 10)
            .unwrap()
            .0
            .is_empty()
    );
    // Streaming message stays unindexed across v26 backfill.
    assert!(
        store
            .search_messages("streaming_only_reasoning", 10)
            .unwrap()
            .0
            .is_empty()
    );
    assert_eq!(store.recover_interrupted_messages().unwrap(), 1);
    assert_eq!(
        store
            .search_messages("streaming_only_reasoning", 10)
            .unwrap()
            .0[0]
            .source,
        SearchHitSource::Reasoning
    );
}

#[test]
fn search_paging_covers_all_hits_beyond_50_without_duplicates_or_skips() {
    use chrono::{Duration, Utc};
    use shale_core::{SearchOptions, SearchSort};
    use std::collections::HashSet;

    let store = mem_store();
    let base_time = Utc::now() - Duration::hours(200);
    let mut all_expected = HashSet::new();

    // 125 messages across 25 conversations with identical BM25 scores and distinct timestamps.
    // Titles intentionally omit "python" so this test isolates pure message paging.
    for c_idx in 0..25 {
        let conv = Conversation::new(format!("Chat {c_idx}"));
        store.create_conversation(&conv).unwrap();
        let mut msgs = Vec::new();
        for m_idx in 0..5 {
            let mut msg =
                Message::user(conv.id, None, format!("python topic item {c_idx} {m_idx}"));
            msg.created_at = base_time + Duration::minutes((c_idx * 5 + m_idx) as i64);
            all_expected.insert(Some(msg.id));
            msgs.push(msg);
        }
        store.insert_messages(&msgs).unwrap();
    }

    for sort in [SearchSort::Relevance, SearchSort::Newest] {
        let mut seen = Vec::new();
        let mut offset = 0usize;
        let mut pages = 0usize;
        loop {
            let page = store
                .search_messages_page(
                    "python",
                    50,
                    SearchOptions {
                        sort,
                        offset,
                        ..SearchOptions::default()
                    },
                )
                .unwrap();
            pages += 1;
            assert!(!page.query_truncated);
            seen.extend(page.hits.iter().map(|h| h.message_id));
            offset += page.hits.len();
            if !page.has_more {
                break;
            }
            assert_eq!(page.hits.len(), 50);
        }
        assert_eq!(pages, 3, "expected 50 + 50 + 25 pages for {sort:?}");
        assert_eq!(seen.len(), 125, "expected all 125 hits for {sort:?}");
        let unique: HashSet<_> = seen.iter().copied().collect();
        assert_eq!(unique, all_expected, "no duplicates or skips for {sort:?}");
    }

    // Offset past the end returns empty with has_more = false.
    let tail = store
        .search_messages_page(
            "python",
            50,
            SearchOptions {
                offset: 125,
                ..SearchOptions::default()
            },
        )
        .unwrap();
    assert!(tail.hits.is_empty());
    assert!(!tail.has_more);

    // Exact boundary (125 limit on 125 rows) sets has_more = false.
    let exact = store
        .search_messages_page("python", 125, SearchOptions::default())
        .unwrap();
    assert_eq!(exact.hits.len(), 125);
    assert!(!exact.has_more);
}

#[test]
fn search_relevance_breaks_ties_by_recency_and_newest_prioritizes_date() {
    use chrono::{Duration, Utc};
    use shale_core::{SearchOptions, SearchSort};

    let store = mem_store();
    let now = Utc::now();

    let conv = Conversation::new("Ranking");
    store.create_conversation(&conv).unwrap();

    // Older message inserted *after* newer message to prove created_at (not seq) breaks ties.
    let mut equal_new = Message::user(conv.id, None, "widget alpha note");
    equal_new.created_at = now - Duration::days(2);
    let equal_new_id = equal_new.id;

    let mut equal_old = Message::user(conv.id, None, "widget bravo note");
    equal_old.created_at = now - Duration::days(20);
    let equal_old_id = equal_old.id;

    // Much older message repeating "widget" heavily -> highest BM25 relevance.
    let mut dense_oldest = Message::user(
        conv.id,
        None,
        "widget widget widget widget widget widget widget",
    );
    dense_oldest.created_at = now - Duration::days(90);
    let dense_oldest_id = dense_oldest.id;

    // Very recent single-mention message.
    let mut freshest = Message::user(conv.id, None, "widget delta note");
    freshest.created_at = now;
    let freshest_id = freshest.id;

    store
        .insert_messages(&[equal_new, equal_old, dense_oldest, freshest])
        .unwrap();

    let rel_hits = store
        .search_messages_page(
            "widget",
            10,
            SearchOptions {
                sort: SearchSort::Relevance,
                ..SearchOptions::default()
            },
        )
        .unwrap()
        .hits;
    assert_eq!(rel_hits.len(), 4);
    assert_eq!(rel_hits[0].message_id, Some(dense_oldest_id));
    // Equal-length single-mention matches break BM25 ties newest-first by created_at.
    assert_eq!(
        rel_hits[1..]
            .iter()
            .map(|h| h.message_id)
            .collect::<Vec<_>>(),
        vec![Some(freshest_id), Some(equal_new_id), Some(equal_old_id)]
    );

    let newest_hits = store
        .search_messages_page(
            "widget",
            10,
            SearchOptions {
                sort: SearchSort::Newest,
                ..SearchOptions::default()
            },
        )
        .unwrap()
        .hits;
    assert_eq!(
        newest_hits.iter().map(|h| h.message_id).collect::<Vec<_>>(),
        vec![
            Some(freshest_id),
            Some(equal_new_id),
            Some(equal_old_id),
            Some(dense_oldest_id)
        ]
    );
}

#[test]
fn search_grouping_filters_expansion_and_cjk_work_together() {
    use chrono::{Duration, Utc};
    use shale_core::{Role, SearchOptions, SearchSort};

    let store = mem_store();
    let now = Utc::now();

    // Titles intentionally omit "python" so grouping assertions isolate message hits.
    let noisy = Conversation::new("Noisy Chat");
    let quiet = Conversation::new("Quiet Chat");
    let cjk = Conversation::new("CJK Chat");
    store.create_conversation(&noisy).unwrap();
    store.create_conversation(&quiet).unwrap();
    store.create_conversation(&cjk).unwrap();

    // 60 matching messages in `noisy` would fill an ungrouped top-50 page and hide `quiet`.
    let mut noisy_msgs = Vec::new();
    for i in 0..60 {
        let mut msg = Message::assistant(
            noisy.id,
            None,
            ProviderKind::OpenAi,
            "gpt-4o",
            format!(
                "python python python entry {i} {}",
                if i % 2 == 0 { "`x`" } else { "plain" }
            ),
            MessageStatus::Complete,
        );
        msg.created_at = now - Duration::minutes(60 - i as i64);
        noisy_msgs.push(msg);
    }
    store.insert_messages(&noisy_msgs).unwrap();

    let mut quiet_user = Message::user(quiet.id, None, "python question `fn main() {}`");
    quiet_user.created_at = now;
    let quiet_user_id = quiet_user.id;
    store.insert_message(&quiet_user).unwrap();

    // CJK conversation with 3 matching hits for grouping verification.
    let cjk_msgs = [
        Message::user(cjk.id, None, "我喜欢用Rust编程"),
        Message::user(cjk.id, None, "每天学习编程技巧"),
        Message::assistant(
            cjk.id,
            None,
            ProviderKind::OpenAi,
            "gpt-4o",
            "编程需要练习 `let x = 1;`",
            MessageStatus::Complete,
        ),
    ];
    store.insert_messages(&cjk_msgs).unwrap();

    // Ungrouped top 50 is completely filled by `noisy`.
    let ungrouped = store
        .search_messages_page("python", 50, SearchOptions::default())
        .unwrap();
    assert_eq!(ungrouped.hits.len(), 50);
    assert!(ungrouped.has_more);
    assert!(ungrouped.hits.iter().all(|h| h.conversation_id == noisy.id));
    assert!(ungrouped.hits.iter().all(|h| h.more_in_conversation == 0));

    // Grouped returns both conversations with accurate more_in_conversation counts.
    let grouped = store
        .search_messages_page(
            "python",
            50,
            SearchOptions {
                group_by_conversation: true,
                sort: SearchSort::Newest,
                ..SearchOptions::default()
            },
        )
        .unwrap();
    assert_eq!(grouped.hits.len(), 2);
    assert!(!grouped.has_more);
    assert_eq!(grouped.hits[0].conversation_id, quiet.id);
    assert_eq!(grouped.hits[0].message_id, Some(quiet_user_id));
    assert_eq!(grouped.hits[0].more_in_conversation, 0);
    assert_eq!(grouped.hits[1].conversation_id, noisy.id);
    assert_eq!(grouped.hits[1].more_in_conversation, 59);

    // Expanding `noisy` with `has_code = true` returns exactly the 30 code-bearing hits in pages.
    let exp1 = store
        .search_messages_page(
            "python",
            20,
            SearchOptions {
                has_code: true,
                sort: SearchSort::Newest,
                conversation_id: Some(noisy.id),
                offset: 0,
                ..SearchOptions::default()
            },
        )
        .unwrap();
    assert_eq!(exp1.hits.len(), 20);
    assert!(exp1.has_more);
    assert!(
        exp1.hits
            .iter()
            .all(|h| h.conversation_id == noisy.id && h.has_code)
    );

    let exp2 = store
        .search_messages_page(
            "python",
            20,
            SearchOptions {
                has_code: true,
                sort: SearchSort::Newest,
                conversation_id: Some(noisy.id),
                offset: 20,
                ..SearchOptions::default()
            },
        )
        .unwrap();
    assert_eq!(exp2.hits.len(), 10);
    assert!(!exp2.has_more);

    // Grouped + role + has_code filters combine before grouping.
    let cjk_grouped = store
        .search_messages_page(
            "编程",
            10,
            SearchOptions {
                group_by_conversation: true,
                role: Some(Role::User),
                ..SearchOptions::default()
            },
        )
        .unwrap();
    assert_eq!(cjk_grouped.hits.len(), 1);
    assert_eq!(cjk_grouped.hits[0].conversation_id, cjk.id);
    assert_eq!(cjk_grouped.hits[0].more_in_conversation, 1);
}

#[test]
fn search_paging_preserves_title_hits_and_overflow_without_skips_or_duplicates() {
    use shale_core::{SearchHitSource, SearchOptions};
    use std::collections::HashSet;

    let store = mem_store();
    let mut expected_titles = HashSet::new();
    let mut expected_msgs = HashSet::new();
    // 14 title-matching empty chats (> MAX_TITLE_HITS = 10) + 12 message hits.
    for i in 0..14 {
        let conv = Conversation::new(format!("Helios Title {i}"));
        store.create_conversation(&conv).unwrap();
        expected_titles.insert(conv.id);
    }
    let body_conv = Conversation::new("Body Only");
    store.create_conversation(&body_conv).unwrap();
    let mut msgs = Vec::new();
    for i in 0..12 {
        let msg = Message::user(body_conv.id, None, format!("helios detail entry {i}"));
        expected_msgs.insert(msg.id);
        msgs.push(msg);
    }
    store.insert_messages(&msgs).unwrap();

    let mut seen_titles = Vec::new();
    let mut seen_msgs = Vec::new();
    let mut offset = 0usize;
    loop {
        let page = store
            .search_messages_page(
                "helios",
                15,
                SearchOptions {
                    offset,
                    ..SearchOptions::default()
                },
            )
            .unwrap();
        if offset == 0 {
            // Page 1 reserves 10 title hits first, then fills with message hits.
            assert_eq!(
                page.hits
                    .iter()
                    .filter(|h| h.source == SearchHitSource::Title)
                    .count(),
                10
            );
            assert_eq!(
                page.hits
                    .iter()
                    .filter(|h| h.source == SearchHitSource::Content)
                    .count(),
                5
            );
        }
        for hit in &page.hits {
            if let Some(mid) = hit.message_id {
                seen_msgs.push(mid);
            } else {
                seen_titles.push(hit.conversation_id);
            }
        }
        offset += page.hits.len();
        if !page.has_more {
            break;
        }
    }
    assert_eq!(seen_titles.len(), 14);
    assert_eq!(
        seen_titles.into_iter().collect::<HashSet<_>>(),
        expected_titles
    );
    assert_eq!(seen_msgs.len(), 12);
    assert_eq!(seen_msgs.into_iter().collect::<HashSet<_>>(), expected_msgs);
}

#[test]
fn search_reports_query_truncation_for_terms_and_unspaced_scripts() {
    use shale_core::SearchOptions;

    let store = mem_store();
    let conv = Conversation::new("Truncation");
    store.create_conversation(&conv).unwrap();
    let sixteen_words = (1..=16)
        .map(|i| format!("word{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let seventeen_words = format!("{sixteen_words} word17");
    store
        .insert_message(&Message::user(conv.id, None, sixteen_words.clone()))
        .unwrap();

    // Exactly 16 searchable terms (plus trailing punctuation) is NOT truncated.
    let exact_page = store
        .search_messages_page(
            &format!("{sixteen_words} --- !!!"),
            10,
            SearchOptions::default(),
        )
        .unwrap();
    assert_eq!(exact_page.hits.len(), 1);
    assert!(!exact_page.query_truncated);

    // 17 searchable terms drops the 17th and sets query_truncated = true.
    let over_page = store
        .search_messages_page(&seventeen_words, 10, SearchOptions::default())
        .unwrap();
    assert_eq!(over_page.hits.len(), 1);
    assert!(over_page.query_truncated);

    // >64 unspaced-script characters sets query_truncated = true.
    let cjk_65 = "漢".repeat(65);
    let cjk_page = store
        .search_messages_page(&cjk_65, 10, SearchOptions::default())
        .unwrap();
    assert!(cjk_page.query_truncated);

    // Exactly 64 unspaced-script characters is NOT truncated.
    let cjk_64 = "漢".repeat(64);
    let cjk_exact = store
        .search_messages_page(&cjk_64, 10, SearchOptions::default())
        .unwrap();
    assert!(!cjk_exact.query_truncated);
}

#[test]
fn search_archived_scope_filters_titles_messages_grouping_fast_path_and_overflow_counts() {
    use shale_core::{SearchArchivedScope, SearchHitSource, SearchOptions, SearchSort};
    use std::collections::HashSet;

    let store = mem_store();

    // Before any conversation is archived, `Only` short-circuits to empty cleanly.
    let active_only_conv = Conversation::new("Nebula Active Lead");
    store.create_conversation(&active_only_conv).unwrap();
    store
        .insert_message(&Message::user(
            active_only_conv.id,
            None,
            "nebula active body one",
        ))
        .unwrap();
    let empty_only = store
        .search_messages_page(
            "nebula",
            50,
            SearchOptions {
                archived: SearchArchivedScope::Only,
                ..SearchOptions::default()
            },
        )
        .unwrap();
    assert!(empty_only.hits.is_empty());
    assert!(!empty_only.has_more);

    // Seed 12 active title-matching chats (> MAX_TITLE_HITS = 10) and 12 archived title-matching
    // chats so overflow title paging exercises `count_matching_messages` with archived predicates.
    let mut active_titles = HashSet::from([active_only_conv.id]);
    let mut archived_titles = HashSet::new();
    for i in 0..11 {
        let conv = Conversation::new(format!("Nebula Active Title {i}"));
        store.create_conversation(&conv).unwrap();
        active_titles.insert(conv.id);
    }
    for i in 0..12 {
        let mut conv = Conversation::new(format!("Nebula Archived Title {i}"));
        conv.archived = true;
        store.create_conversation(&conv).unwrap();
        archived_titles.insert(conv.id);
    }

    // Add an archived conversation with 3 matching messages (non-matching title) and 2 extra
    // matching messages on the active conversation.
    let mut archived_body = Conversation::new("Vaulted Notes");
    archived_body.archived = true;
    store.create_conversation(&archived_body).unwrap();
    for i in 0..3 {
        store
            .insert_message(&Message::user(
                archived_body.id,
                None,
                format!("nebula archived secret {i}"),
            ))
            .unwrap();
    }
    store
        .insert_message(&Message::user(
            active_only_conv.id,
            None,
            "nebula active body two",
        ))
        .unwrap();

    // Helper to collect all hits across pages for a given SearchOptions.
    let collect_all = |opts: SearchOptions| {
        let mut out = Vec::new();
        let mut offset = 0usize;
        loop {
            let mut page_opts = opts.clone();
            page_opts.offset = offset;
            let page = store.search_messages_page("nebula", 7, page_opts).unwrap();
            offset += page.hits.len();
            out.extend(page.hits);
            if !page.has_more {
                break;
            }
        }
        out
    };

    // 1. Default (`Exclude`) hides all archived titles and messages in both Relevance and Newest.
    for sort in [SearchSort::Relevance, SearchSort::Newest] {
        let hits = collect_all(SearchOptions {
            sort,
            ..SearchOptions::default()
        });
        assert!(hits.iter().all(|h| !h.archived), "Exclude leaked archived");
        let titles: HashSet<_> = hits
            .iter()
            .filter(|h| h.source == SearchHitSource::Title)
            .map(|h| h.conversation_id)
            .collect();
        let msgs: Vec<_> = hits
            .iter()
            .filter(|h| h.source == SearchHitSource::Content)
            .collect();
        assert_eq!(titles, active_titles);
        assert_eq!(msgs.len(), 2);
        assert!(
            msgs.iter()
                .all(|h| h.conversation_id == active_only_conv.id)
        );
    }

    // 2. `Include` returns both active and archived titles & messages with accurate `hit.archived`.
    let included = collect_all(SearchOptions {
        archived: SearchArchivedScope::Include,
        ..SearchOptions::default()
    });
    let inc_titles: HashSet<_> = included
        .iter()
        .filter(|h| h.source == SearchHitSource::Title)
        .map(|h| h.conversation_id)
        .collect();
    assert_eq!(
        inc_titles.len(),
        active_titles.len() + archived_titles.len()
    );
    assert!(
        included
            .iter()
            .filter(|h| archived_titles.contains(&h.conversation_id)
                || h.conversation_id == archived_body.id)
            .all(|h| h.archived)
    );
    assert!(
        included
            .iter()
            .filter(|h| active_titles.contains(&h.conversation_id))
            .all(|h| !h.archived)
    );
    assert_eq!(
        included
            .iter()
            .filter(|h| h.source == SearchHitSource::Content)
            .count(),
        5
    );

    // 3. `Only` returns exclusively archived hits (titles + messages + grouped counts).
    let only_hits = collect_all(SearchOptions {
        archived: SearchArchivedScope::Only,
        ..SearchOptions::default()
    });
    assert!(only_hits.iter().all(|h| h.archived));
    let only_titles: HashSet<_> = only_hits
        .iter()
        .filter(|h| h.source == SearchHitSource::Title)
        .map(|h| h.conversation_id)
        .collect();
    assert_eq!(only_titles, archived_titles);
    assert_eq!(
        only_hits
            .iter()
            .filter(|h| h.source == SearchHitSource::Content)
            .count(),
        3
    );

    let grouped_only = store
        .search_messages_page(
            "nebula",
            50,
            SearchOptions {
                archived: SearchArchivedScope::Only,
                group_by_conversation: true,
                role: Some(shale_core::Role::User),
                ..SearchOptions::default()
            },
        )
        .unwrap();
    assert_eq!(grouped_only.hits.len(), 1);
    assert_eq!(grouped_only.hits[0].conversation_id, archived_body.id);
    assert!(grouped_only.hits[0].archived);
    assert_eq!(grouped_only.hits[0].more_in_conversation, 2);

    // 4. Live archive/unarchive toggle immediately updates default Exclude search visibility.
    store
        .set_conversation_archived(active_only_conv.id, true)
        .unwrap();
    let after_archive = store
        .search_messages_page("nebula", 50, SearchOptions::default())
        .unwrap();
    assert!(
        after_archive
            .hits
            .iter()
            .all(|h| h.conversation_id != active_only_conv.id)
    );
    store
        .set_conversation_archived(active_only_conv.id, false)
        .unwrap();
    let after_unarchive = store
        .search_messages_page("nebula", 50, SearchOptions::default())
        .unwrap();
    assert!(
        after_unarchive
            .hits
            .iter()
            .any(|h| h.conversation_id == active_only_conv.id)
    );
}

#[test]
fn search_tag_filter_normalizes_and_hydrates_hit_tags() {
    use shale_core::{Role, SearchArchivedScope, SearchHitSource, SearchOptions, SearchSort};

    let store = mem_store();

    let mut tagged_active = Conversation::new("Cobalt Rust Title");
    tagged_active.tags = vec!["Rust Lang".into(), "sqlite".into()];
    store.create_conversation(&tagged_active).unwrap();
    store
        .insert_message(&Message::user(
            tagged_active.id,
            None,
            "cobalt `fn query()` active",
        ))
        .unwrap();
    store
        .insert_message(&Message::user(
            tagged_active.id,
            None,
            "cobalt second active note",
        ))
        .unwrap();

    let mut tagged_archived = Conversation::new("Cobalt Archived Title");
    tagged_archived.archived = true;
    tagged_archived.tags = vec!["rust-lang".into()];
    store.create_conversation(&tagged_archived).unwrap();
    store
        .insert_message(&Message::user(
            tagged_archived.id,
            None,
            "cobalt archived note",
        ))
        .unwrap();

    let untagged = Conversation::new("Cobalt Untagged");
    store.create_conversation(&untagged).unwrap();
    store
        .insert_message(&Message::user(untagged.id, None, "cobalt untagged note"))
        .unwrap();

    // Unnormalized tag input (`" #RUST  Lang "`) normalizes to `"rust-lang"` and excludes archived by default.
    let active_tagged = store
        .search_messages_page(
            "cobalt",
            50,
            SearchOptions {
                tag: Some("  #RUST  Lang ".into()),
                ..SearchOptions::default()
            },
        )
        .unwrap();
    assert_eq!(active_tagged.hits.len(), 3); // 1 title + 2 messages
    assert!(
        active_tagged
            .hits
            .iter()
            .all(|h| h.conversation_id == tagged_active.id
                && !h.archived
                && h.tags == vec!["rust-lang", "sqlite"])
    );
    assert!(
        active_tagged
            .hits
            .iter()
            .any(|h| h.source == SearchHitSource::Title)
    );

    // Include archived + tag returns both active and archived tagged conversations.
    let all_tagged = store
        .search_messages_page(
            "cobalt",
            50,
            SearchOptions {
                archived: SearchArchivedScope::Include,
                tag: Some("rust-lang".into()),
                sort: SearchSort::Newest,
                ..SearchOptions::default()
            },
        )
        .unwrap();
    assert_eq!(all_tagged.hits.len(), 5); // 2 titles + 3 messages
    assert!(
        all_tagged
            .hits
            .iter()
            .any(|h| h.conversation_id == tagged_archived.id
                && h.archived
                && h.tags == vec!["rust-lang"])
    );

    // Tag + grouped + role + has_code combines cleanly in SQL.
    let code_tagged = store
        .search_messages_page(
            "cobalt",
            50,
            SearchOptions {
                tag: Some("sqlite".into()),
                role: Some(Role::User),
                has_code: true,
                group_by_conversation: true,
                ..SearchOptions::default()
            },
        )
        .unwrap();
    assert_eq!(code_tagged.hits.len(), 1);
    assert_eq!(code_tagged.hits[0].conversation_id, tagged_active.id);
    assert_eq!(code_tagged.hits[0].tags, vec!["rust-lang", "sqlite"]);

    // Punctuation-only or missing tag returns empty cleanly.
    for empty_tag in ["###", "   ", "nonexistent-tag"] {
        let empty = store
            .search_messages_page(
                "cobalt",
                50,
                SearchOptions {
                    tag: Some(empty_tag.into()),
                    ..SearchOptions::default()
                },
            )
            .unwrap();
        assert!(
            empty.hits.is_empty(),
            "expected empty for tag {empty_tag:?}"
        );
    }
}

#[test]
fn search_nested_folder_subtree_depth_4_and_empty_results() {
    use shale_core::{
        Folder, FolderId, MAX_FOLDER_DEPTH, SearchArchivedScope, SearchHitSource, SearchOptions,
        SearchSort,
    };
    use std::collections::HashSet;

    assert_eq!(MAX_FOLDER_DEPTH, 4);
    let store = mem_store();

    // Build depth-4 nested chain: L0 -> L1 -> L2 -> L3, plus a sibling folder and an empty folder.
    let f0 = Folder::new("Work", 0);
    let mut f1 = Folder::new("Backend", 0);
    f1.parent_id = Some(f0.id);
    let mut f2 = Folder::new("SQLite", 0);
    f2.parent_id = Some(f1.id);
    let mut f3 = Folder::new("FTS5", 0);
    f3.parent_id = Some(f2.id);
    let sibling = Folder::new("Personal", 1);
    let empty_folder = Folder::new("Empty", 2);
    for folder in [&f0, &f1, &f2, &f3, &sibling, &empty_folder] {
        store.create_folder(folder).unwrap();
    }

    let make_chat =
        |title: &str, folder_id: Option<FolderId>, archived: bool, tag: Option<&str>| {
            let mut conv = Conversation::new(title);
            conv.folder_id = folder_id;
            conv.archived = archived;
            if let Some(t) = tag {
                conv.tags = vec![t.to_owned()];
            }
            store.create_conversation(&conv).unwrap();
            store
                .insert_message(&Message::user(
                    conv.id,
                    None,
                    format!("quartz body for {title}"),
                ))
                .unwrap();
            conv.id
        };

    let c0 = make_chat("Quartz L0", Some(f0.id), false, Some("core"));
    let c1 = make_chat("Quartz L1", Some(f1.id), false, None);
    let c2 = make_chat("Quartz L2", Some(f2.id), false, Some("core"));
    let c3 = make_chat("Quartz L3", Some(f3.id), false, Some("core"));
    let c3_archived = make_chat("Quartz L3 Archived", Some(f3.id), true, Some("core"));
    let c_sibling = make_chat("Quartz Sibling", Some(sibling.id), false, Some("core"));
    let c_unfiled = make_chat("Quartz Unfiled", None, false, Some("core"));

    // Root folder `f0` with default Exclude covers L0..L3 active chats (both titles & messages),
    // excluding Sibling, Unfiled, and archived L3.
    let root_active = store
        .search_messages_page(
            "quartz",
            50,
            SearchOptions {
                folder_id: Some(f0.id),
                ..SearchOptions::default()
            },
        )
        .unwrap();
    let root_convs: HashSet<_> = root_active.hits.iter().map(|h| h.conversation_id).collect();
    assert_eq!(root_convs, HashSet::from([c0, c1, c2, c3]));
    assert!(!root_convs.contains(&c_sibling));
    assert!(!root_convs.contains(&c_unfiled));
    assert!(!root_convs.contains(&c3_archived));
    assert_eq!(
        root_active
            .hits
            .iter()
            .filter(|h| h.source == SearchHitSource::Title)
            .count(),
        4
    );
    assert_eq!(
        root_active
            .hits
            .iter()
            .filter(|h| h.source == SearchHitSource::Content)
            .count(),
        4
    );
    // Every returned hit carries its exact folder_id.
    for hit in &root_active.hits {
        let expected_folder = if hit.conversation_id == c0 {
            Some(f0.id)
        } else if hit.conversation_id == c1 {
            Some(f1.id)
        } else if hit.conversation_id == c2 {
            Some(f2.id)
        } else {
            Some(f3.id)
        };
        assert_eq!(hit.folder_id, expected_folder);
    }

    // Subtree at depth 3 (`f2`) includes ONLY L2 and L3 (and archived L3 when Include is set).
    let sub_f2_inc = store
        .search_messages_page(
            "quartz",
            50,
            SearchOptions {
                folder_id: Some(f2.id),
                archived: SearchArchivedScope::Include,
                sort: SearchSort::Newest,
                ..SearchOptions::default()
            },
        )
        .unwrap();
    let sub_f2_convs: HashSet<_> = sub_f2_inc.hits.iter().map(|h| h.conversation_id).collect();
    assert_eq!(sub_f2_convs, HashSet::from([c2, c3, c3_archived]));

    // Leaf folder (`f3`) + `archived: Only` matches ONLY `c3_archived`.
    let leaf_only = store
        .search_messages_page(
            "quartz",
            50,
            SearchOptions {
                folder_id: Some(f3.id),
                archived: SearchArchivedScope::Only,
                ..SearchOptions::default()
            },
        )
        .unwrap();
    let leaf_convs: HashSet<_> = leaf_only.hits.iter().map(|h| h.conversation_id).collect();
    assert_eq!(leaf_convs, HashSet::from([c3_archived]));
    assert!(
        leaf_only
            .hits
            .iter()
            .all(|h| h.archived && h.folder_id == Some(f3.id))
    );

    // Combined folder subtree (`f0`) + tag (`core`) + grouped search skips untagged `c1`.
    let combined = store
        .search_messages_page(
            "quartz",
            50,
            SearchOptions {
                folder_id: Some(f0.id),
                tag: Some("core".into()),
                group_by_conversation: true,
                role: Some(shale_core::Role::User),
                ..SearchOptions::default()
            },
        )
        .unwrap();
    let combined_convs: HashSet<_> = combined.hits.iter().map(|h| h.conversation_id).collect();
    assert_eq!(combined_convs, HashSet::from([c0, c2, c3]));

    // Empty folder and nonexistent folder both return empty cleanly.
    for target in [empty_folder.id, FolderId::new()] {
        let empty = store
            .search_messages_page(
                "quartz",
                50,
                SearchOptions {
                    folder_id: Some(target),
                    archived: SearchArchivedScope::Include,
                    ..SearchOptions::default()
                },
            )
            .unwrap();
        assert!(empty.hits.is_empty());
        assert!(!empty.has_more);
    }
}

#[test]
fn search_archived_scope_wal_snapshot_prevents_concurrent_archive_leaks() {
    use shale_core::{SearchArchivedScope, SearchOptions, SearchSort};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("wal_search_race.db");
    let store = Arc::new(Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap());
    assert!(
        store.read_pool_size() > 0,
        "file-backed store must use WAL read pool"
    );

    // Seed conversations matching "walrace" in both titles and bodies, plus extra
    // title matches (> MAX_TITLE_HITS = 10) so title probes, fast-path excluded rowids,
    // message rowid fetches, and overflow title paging all execute concurrently.
    let mut toggled_ids = Vec::new();
    for i in 0..3 {
        let conv = Conversation::new(format!("Walrace Toggled Chat {i}"));
        store.create_conversation(&conv).unwrap();
        let msgs: Vec<Message> = (0..12)
            .map(|m| Message::user(conv.id, None, format!("walrace toggled {i} entry {m}")))
            .collect();
        store.insert_messages(&msgs).unwrap();
        toggled_ids.push(conv.id);
    }
    for i in 0..9 {
        let conv = Conversation::new(format!("Walrace Overflow Title {i}"));
        store.create_conversation(&conv).unwrap();
    }

    let start = Arc::new(Barrier::new(3));
    let done = Arc::new(AtomicBool::new(false));
    let exclude_reads = Arc::new(AtomicUsize::new(0));
    let only_reads = Arc::new(AtomicUsize::new(0));

    let writer_store = Arc::clone(&store);
    let writer_start = Arc::clone(&start);
    let writer_done = Arc::clone(&done);
    let writer_ids = toggled_ids.clone();
    let writer = thread::spawn(move || {
        writer_start.wait();
        for _ in 0..80 {
            // Cross 0 -> 1 -> 2 -> 3 -> 2 -> 1 -> 0 archived transitions repeatedly.
            for &id in &writer_ids {
                writer_store.set_conversation_archived(id, true).unwrap();
            }
            for &id in &writer_ids {
                writer_store.set_conversation_archived(id, false).unwrap();
            }
        }
        writer_done.store(true, Ordering::Release);
    });

    let mut readers = Vec::new();
    for reader_idx in 0..2 {
        let reader_store = Arc::clone(&store);
        let reader_start = Arc::clone(&start);
        let reader_done = Arc::clone(&done);
        let exclude_counter = Arc::clone(&exclude_reads);
        let only_counter = Arc::clone(&only_reads);
        readers.push(thread::spawn(move || {
            reader_start.wait();
            let queries = [
                (SearchArchivedScope::Exclude, SearchSort::Relevance, false, 0),
                (SearchArchivedScope::Exclude, SearchSort::Newest, false, 0),
                (SearchArchivedScope::Exclude, SearchSort::Relevance, true, 0),
                (
                    SearchArchivedScope::Exclude,
                    SearchSort::Relevance,
                    false,
                    10,
                ),
                (SearchArchivedScope::Only, SearchSort::Relevance, false, 0),
                (SearchArchivedScope::Only, SearchSort::Newest, false, 0),
            ];
            let mut iter = reader_idx;
            while !reader_done.load(Ordering::Acquire) || iter < 60 {
                let (archived, sort, group_by_conversation, offset) = queries[iter % queries.len()];
                let page = reader_store
                    .search_messages_page(
                        "walrace",
                        25,
                        SearchOptions {
                            archived,
                            sort,
                            group_by_conversation,
                            offset,
                            ..SearchOptions::default()
                        },
                    )
                    .unwrap();
                match archived {
                    SearchArchivedScope::Exclude => {
                        exclude_counter.fetch_add(1, Ordering::Relaxed);
                        for hit in &page.hits {
                            assert!(
                                !hit.archived,
                                "Exclude leaked archived hit {hit:?} under concurrent archive toggle (sort={sort:?}, grouped={group_by_conversation}, offset={offset})"
                            );
                        }
                    }
                    SearchArchivedScope::Only => {
                        only_counter.fetch_add(1, Ordering::Relaxed);
                        for hit in &page.hits {
                            assert!(
                                hit.archived,
                                "Only leaked non-archived hit {hit:?} under concurrent archive toggle (sort={sort:?}, grouped={group_by_conversation}, offset={offset})"
                            );
                        }
                    }
                    SearchArchivedScope::Include => {}
                }
                iter += 1;
            }
        }));
    }

    writer.join().unwrap();
    for reader in readers {
        reader.join().unwrap();
    }
    assert!(exclude_reads.load(Ordering::Relaxed) >= 40);
    assert!(only_reads.load(Ordering::Relaxed) >= 20);
}
