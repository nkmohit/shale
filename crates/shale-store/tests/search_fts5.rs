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
    assert_eq!(stem_hits[0].message_id, m1_id);

    // Prefix search
    let (prefix_hits, _) = store.search_messages("concurr*", 10).unwrap();
    assert_eq!(prefix_hits.len(), 1);
    assert_eq!(prefix_hits[0].message_id, m1_id);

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
    assert_eq!(updated_hits[0].message_id, m3_id);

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
    assert!(!unfiltered.iter().any(|h| h.message_id == user_plain_id));
    assert!(!unfiltered.iter().any(|h| h.message_id == fenced_id));
    assert!(!unfiltered.iter().any(|h| h.message_id == user_code_id));

    // Role filter finds both user messages beyond the unfiltered top 50.
    let (user_hits, _) = store
        .search_messages_filtered("tokio", 50, Some(Role::User), false)
        .unwrap();
    assert_eq!(user_hits.len(), 2);
    assert!(user_hits.iter().all(|h| h.role == Role::User));
    let user_plain_hit = user_hits
        .iter()
        .find(|h| h.message_id == user_plain_id)
        .expect("plain user hit must be returned");
    assert!(!user_plain_hit.has_code);
    let user_code_hit = user_hits
        .iter()
        .find(|h| h.message_id == user_code_id)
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
        .find(|h| h.message_id == fenced_id)
        .expect("distant fenced code hit must be returned");
    assert!(
        !fenced_hit.snippet.contains('`'),
        "fenced block must be outside the snippet to prove full-content SQL check: {:?}",
        fenced_hit.snippet
    );
    assert!(code_hits.iter().any(|h| h.message_id == user_code_id));
    assert!(code_hits.iter().any(|h| h.message_id == sys_id));

    // Combined role + has_code narrows to exact matches for each role.
    let (user_code_only, _) = store
        .search_messages_filtered("tokio", 50, Some(Role::User), true)
        .unwrap();
    assert_eq!(user_code_only.len(), 1);
    assert_eq!(user_code_only[0].message_id, user_code_id);
    assert!(user_code_only[0].has_code);

    let (assistant_code_only, _) = store
        .search_messages_filtered("tokio", 50, Some(Role::Assistant), true)
        .unwrap();
    assert_eq!(assistant_code_only.len(), 1);
    assert_eq!(assistant_code_only[0].message_id, fenced_id);
    assert!(assistant_code_only[0].has_code);

    let (system_only, _) = store
        .search_messages_filtered("tokio", 50, Some(Role::System), true)
        .unwrap();
    assert_eq!(system_only.len(), 1);
    assert_eq!(system_only[0].message_id, sys_id);
    assert!(system_only[0].has_code);

    // Unfiltered query with larger limit also accurately sets has_code per hit.
    let (all_hits, _) = store.search_messages("tokio", 100).unwrap();
    assert_eq!(all_hits.len(), 64);
    assert_eq!(all_hits.iter().filter(|h| h.has_code).count(), 3);
}
