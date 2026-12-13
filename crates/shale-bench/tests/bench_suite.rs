//! End-to-end integration tests for `shale-bench`:
//! - Deterministic seed corpus generation & SQLite FTS5 / JSON / ChatGPT exports
//! - 10,000-node branching `ConversationTree` load & depth-1,000 `switch_sibling`
//! - OpenAI-compatible `axum` mock SSE server & 4-way Arena 8 ms frame coalescer
//! - Multi-process child-tree `VmRSS` + `smaps_rollup` `PSS` summation & CSV schema
//! - Deterministic CI benchmark suite runner & Markdown/CSV report generation

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use serde_json::Value;
use shale_bench::{
    AppTargetSpec, COMPARE_CSV_HEADER, CiRunConfig, CompareConfig, DEFAULT_KNOWLEDGE_BENCH_QUERIES,
    DEFAULT_KNOWLEDGE_DOC_COUNT, DEFAULT_SEED, GateStatus, KnowledgeBenchConfig, MOCK_ARENA_MODELS,
    MockServerConfig, PortableSeedCorpus, SeedConfig, consume_arena_streams, execute_fts5_search,
    export_chatgpt_json, export_portable_json, format_ci_csv, format_ci_markdown,
    format_compare_csv, format_compare_markdown, generate_knowledge_corpus,
    generate_single_branching_tree, open_configured_sqlite, run_ci_suite, run_comparison,
    run_knowledge_gate, seed_sqlite_database, spawn_mock_server,
};
use shale_core::ConversationTree;
use tempfile::TempDir;

#[test]
fn seed_exports_sqlite_fts5_portable_json_and_chatgpt_deterministically() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = SeedConfig::custom(DEFAULT_SEED, 300, 30);

    let sqlite_path = dir.path().join("seed.sqlite");
    let json_a_path = dir.path().join("seed_a.json");
    let json_b_path = dir.path().join("seed_b.json");
    let chatgpt_a_path = dir.path().join("chatgpt_a.json");
    let chatgpt_b_path = dir.path().join("chatgpt_b.json");

    let (convs, msgs) = seed_sqlite_database(cfg, &sqlite_path).expect("seed sqlite");
    assert_eq!(convs, 10);
    assert_eq!(msgs, 300);

    // Verify SQLite WAL mode, row counts, and FTS5 ranked search + adversarial query safety.
    let conn = open_configured_sqlite(&sqlite_path).expect("open sqlite");
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
        .expect("pragma journal_mode");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let fts_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages_fts;", [], |r| r.get(0))
        .expect("count fts rows");
    assert_eq!(fts_rows, 300);

    let hits = execute_fts5_search(&conn, "sqlite checkpoint*", 25).expect("fts5 search");
    assert!(!hits.is_empty(), "expected FTS5 hits on seeded corpus");
    assert!(
        hits.iter().any(|h| h.snippet.contains('[')),
        "expected highlighted snippet markers"
    );

    // Punctuation/operator torture query must never trigger an FTS5 syntax error.
    let safe_hits =
        execute_fts5_search(&conn, "\"unclosed OR NEAR( foo:bar -baz *", 10).expect("safe query");
    let _ = safe_hits.len();

    // Verify byte-for-byte determinism across two separate exports.
    export_portable_json(cfg, &json_a_path).expect("export json a");
    export_portable_json(cfg, &json_b_path).expect("export json b");
    let raw_json_a = fs::read_to_string(&json_a_path).expect("read json a");
    let raw_json_b = fs::read_to_string(&json_b_path).expect("read json b");
    assert_eq!(raw_json_a, raw_json_b);

    let parsed_corpus: PortableSeedCorpus =
        serde_json::from_str(&raw_json_a).expect("parse portable corpus");
    assert_eq!(parsed_corpus.total_conversations, 10);
    assert_eq!(parsed_corpus.total_messages, 300);

    let mut saw_branching_tree = false;
    for seeded in parsed_corpus.conversations {
        let tree = seeded.into_tree().expect("valid ConversationTree");
        if tree.subtree_map().iter().any(|n| n.sibling_count >= 2) {
            saw_branching_tree = true;
        }
    }
    assert!(
        saw_branching_tree,
        "expected seeded corpus to include non-destructive sibling branches"
    );

    // Verify ChatGPT export schema & determinism.
    export_chatgpt_json(cfg, &chatgpt_a_path).expect("export chatgpt a");
    export_chatgpt_json(cfg, &chatgpt_b_path).expect("export chatgpt b");
    let raw_cg_a = fs::read_to_string(&chatgpt_a_path).expect("read chatgpt a");
    let raw_cg_b = fs::read_to_string(&chatgpt_b_path).expect("read chatgpt b");
    assert_eq!(raw_cg_a, raw_cg_b);

    let cg_array: Vec<Value> = serde_json::from_str(&raw_cg_a).expect("parse chatgpt json");
    assert_eq!(cg_array.len(), 10);

    let mut saw_chatgpt_branch = false;
    for item in &cg_array {
        assert!(item.get("current_node").and_then(Value::as_str).is_some());
        let mapping = item
            .get("mapping")
            .and_then(Value::as_object)
            .expect("mapping object");
        // Verify presence of synthetic root node with `parent: null, message: null`.
        let root_count = mapping
            .values()
            .filter(|n| n.get("parent").is_some_and(Value::is_null))
            .count();
        assert_eq!(root_count, 1);

        if mapping.values().any(|n| {
            n.get("children")
                .and_then(Value::as_array)
                .is_some_and(|c| c.len() >= 2)
        }) {
            saw_chatgpt_branch = true;
        }
    }
    assert!(
        saw_chatgpt_branch,
        "ChatGPT export must preserve multi-child branch points"
    );
}

#[test]
fn branching_tree_10k_verifies_depth_1000_sibling_switch() {
    let fixture =
        generate_single_branching_tree(DEFAULT_SEED, 10_000, 1_000).expect("10k tree fixture");
    assert_eq!(fixture.messages.len(), 10_000);
    assert_eq!(fixture.pivot_depth, 1_000);

    let mut tree = ConversationTree::from_messages(fixture.conversation, fixture.messages)
        .expect("reconstruct 10k tree");
    assert_eq!(tree.len(), 10_000);

    let path_to_pivot = tree.active_path(fixture.pivot_primary_id);
    assert_eq!(path_to_pivot.len(), 1_001);

    let t0 = Instant::now();
    let alt_leaf = tree
        .switch_sibling(fixture.pivot_primary_id, 1)
        .expect("switch to alt sibling at depth 1000");
    let switch_elapsed = t0.elapsed();
    assert_ne!(alt_leaf, fixture.pivot_primary_id);
    assert!(
        switch_elapsed < Duration::from_millis(5),
        "depth-1000 switch_sibling took {switch_elapsed:?}"
    );

    let restored_leaf = tree
        .switch_sibling(fixture.pivot_alt_sibling_id, -1)
        .expect("switch back to primary branch");
    assert_ne!(restored_leaf, alt_leaf);
}

#[tokio::test]
async fn mock_sse_server_lists_4_models_and_streams_4way_arena_with_zero_drops() {
    let server = spawn_mock_server(MockServerConfig::ephemeral(240.0, 15, 100))
        .await
        .expect("spawn mock server");
    let base_url = server.base_url_v1();

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("reqwest client");

    // 1. Verify `GET /v1/models` returns 4 distinct Arena models.
    let models_json: Value = client
        .get(format!("{base_url}/models"))
        .send()
        .await
        .expect("GET /v1/models")
        .json()
        .await
        .expect("decode models JSON");
    let data = models_json
        .get("data")
        .and_then(Value::as_array)
        .expect("models data array");
    assert_eq!(data.len(), 4);

    // 2. Verify non-streaming `POST /v1/chat/completions` (`stream: false`).
    let non_stream: Value = client
        .post(format!("{base_url}/chat/completions"))
        .json(&serde_json::json!({
            "model": "shale-mock-alpha",
            "stream": false,
            "max_tokens": 25,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .expect("POST non-stream")
        .json()
        .await
        .expect("decode completion");
    assert_eq!(non_stream["usage"]["completion_tokens"].as_u64(), Some(25));

    // 3. Verify 4-way concurrent Arena SSE streaming through 8 ms frame coalescer.
    let model_ids: Vec<&str> = MOCK_ARENA_MODELS.iter().map(|&(id, ..)| id).collect();
    let arena = consume_arena_streams(
        &base_url,
        &model_ids,
        100,
        Duration::from_millis(8),
        DEFAULT_SEED,
    )
    .await
    .expect("4-way arena stream");

    assert_eq!(arena.columns.len(), 4);
    assert_eq!(arena.expected_total_tokens, 400);
    assert_eq!(arena.total_tokens_received, 400);
    assert_eq!(arena.dropped_tokens, 0);
    assert!(arena.exact_content_match);
    assert!(
        arena.flush_cpu_stats_ms.p95 < 2.0,
        "flush CPU p95 was {:.3} ms",
        arena.flush_cpu_stats_ms.p95
    );

    for col in &arena.columns {
        assert!(col.saw_done_sentinel);
        assert!(
            col.coalesced_flushes < 100,
            "expected 8ms coalescer to merge 240 tok/s chunks (< 100 flushes), got {}",
            col.coalesced_flushes
        );
        assert!(col.content.contains("```rust"));
        assert!(col.content.contains("| Metric "));
        assert!(col.content.contains("µs"));
        assert_eq!(col.usage.map(|u| u.output_tokens), Some(100));
    }

    assert!(server.requests_served() >= 5);
    server.shutdown().await;
}

#[test]
fn compare_harness_sums_multiprocess_tree_rss_pss_and_emits_exact_csv_schema() {
    let dir = TempDir::new().expect("tempdir");
    let helper_path = dir.path().join("mock_electron_tree.py");

    // Helper spawns 2 child processes; parent + both children each fault 4 MiB of physical RAM
    // so the process tree has 3 live processes and > 12 MiB of summed physical pages.
    let script = r#"#!/usr/bin/env python3
import os
import signal
import subprocess
import sys
import time

if len(sys.argv) > 1 and sys.argv[1] == "--worker":
    buf = bytearray(b"\x5A" * (4 * 1024 * 1024))
    while True:
        time.sleep(0.2)

children = [
    subprocess.Popen([sys.executable, __file__, "--worker"]),
    subprocess.Popen([sys.executable, __file__, "--worker"]),
]
parent_buf = bytearray(b"\xA5" * (4 * 1024 * 1024))

def handle_term(signum, frame):
    for c in children:
        try:
            c.terminate()
        except Exception:
            pass
    sys.exit(0)

signal.signal(signal.SIGTERM, handle_term)
time.sleep(0.03)

ready_file = os.environ.get("SHALE_BENCH_READY_FILE")
if ready_file:
    with open(ready_file, "w", encoding="utf-8") as f:
        f.write("ready\n")

while True:
    time.sleep(0.2)
"#;

    fs::write(&helper_path, script).expect("write helper script");
    let mut perms = fs::metadata(&helper_path).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&helper_path, perms).expect("chmod +x");

    let cfg = CompareConfig {
        apps: vec![
            AppTargetSpec {
                name: "tree-helper".to_owned(),
                binary_override: Some(helper_path),
                extra_args: vec!["--use-SHALE_BENCH_READY_FILE".to_owned()],
            },
            AppTargetSpec {
                name: "nonexistent-desktop-client".to_owned(),
                binary_override: None,
                extra_args: Vec::new(),
            },
        ],
        runs: 3,
        settle_ms: 80,
        startup_timeout_ms: 5_000,
        warm_profile: false,
        strict: false,
    };

    let report = run_comparison(&cfg).expect("run comparison");
    assert_eq!(report.summaries.len(), 1);
    assert_eq!(report.rows.len(), 3);
    assert_eq!(report.skipped_apps.len(), 1);
    assert_eq!(report.skipped_apps[0].0, "nonexistent-desktop-client");

    for (idx, row) in report.rows.iter().enumerate() {
        assert_eq!(row.run_index, idx + 1);
        assert!(
            row.process_count >= 3,
            "expected parent + 2 worker processes (>= 3), got {}",
            row.process_count
        );
        assert!(
            row.tree_rss_kb >= 12_000,
            "expected multi-process tree RSS >= 12,000 KiB, got {} KiB",
            row.tree_rss_kb
        );
        if cfg!(target_os = "linux") {
            let pss = row
                .tree_pss_kb
                .expect("Linux /proc/<pid>/smaps_rollup should yield PSS");
            assert!(pss > 0);
            assert!(
                pss <= row.tree_rss_kb,
                "PSS ({pss} KiB) should not exceed raw VmRSS ({} KiB) when pages are shared",
                row.tree_rss_kb
            );
        }
        assert!(row.notes.contains("ready-file-signal"));
    }

    let csv = format_compare_csv(&report);
    let mut lines = csv.lines();
    assert_eq!(lines.next(), Some(COMPARE_CSV_HEADER));
    assert_eq!(lines.count(), 3);

    let md = format_compare_markdown(&report);
    assert!(md.contains("tree-helper"));
    assert!(md.contains("nonexistent-desktop-client"));
}

#[tokio::test]
async fn ci_suite_executes_all_gates_and_formats_honest_reports() {
    let dir = TempDir::new().expect("tempdir");
    let fake_release_bin = dir.path().join("shale-mock-bin");
    // 1.5 MB dummy binary (< 30 MB budget)
    fs::write(&fake_release_bin, vec![0x7Fu8; 1_500_000]).expect("write mock binary");

    let mut cfg = CiRunConfig::default().with_message_scale(1_200);
    cfg.arena_tps = 300.0;
    cfg.arena_ttft_ms = 10;
    cfg.arena_tokens_per_column = 60;
    cfg.binary_path = Some(fake_release_bin);

    let report = run_ci_suite(&cfg).await.expect("run ci suite");
    assert_eq!(report.gates.len(), 7);
    assert!(
        report
            .gates
            .iter()
            .any(|g| g.gate_id == "gate7_knowledge_hybrid_search"),
        "expected Gate 7 in CI suite report"
    );
    assert!(!report.has_failures());

    for gate in &report.gates {
        assert_eq!(
            gate.status,
            GateStatus::Pass,
            "gate {} failed: {}",
            gate.gate_id,
            gate.notes
        );
    }

    let md = format_ci_markdown(&report);
    assert!(md.contains("# Shale Performance Benchmarks"));
    assert!(md.contains("Host & Build Environment Disclosure"));
    assert!(md.contains("Knowledge Base Hybrid Search"));
    assert!(md.contains("Local Knowledge Base Indexing & Hybrid Search Telemetry"));
    assert!(md.contains("docs/sec"));
    assert!(md.contains("Run `shale-bench compare` on target hardware"));

    let csv = format_ci_csv(&report);
    assert_eq!(csv.lines().count(), 8); // header + 7 gates
    assert!(csv.contains("gate7_knowledge_hybrid_search"));
}

#[test]
fn knowledge_corpus_1000_docs_is_deterministic_multiformat_and_cleaned_up() {
    let dir_a = TempDir::new().expect("tempdir a");
    let dir_b = TempDir::new().expect("tempdir b");
    let root_a = dir_a.path().join("corpus");
    let root_b = dir_b.path().join("corpus");

    let summary_a = generate_knowledge_corpus(&root_a, DEFAULT_SEED, DEFAULT_KNOWLEDGE_DOC_COUNT)
        .expect("generate 1,000 docs (run A)");
    let summary_b = generate_knowledge_corpus(&root_b, DEFAULT_SEED, DEFAULT_KNOWLEDGE_DOC_COUNT)
        .expect("generate 1,000 docs (run B)");

    assert_eq!(summary_a, summary_b);
    assert_eq!(summary_a.total_docs, 1_000);
    assert_eq!(
        summary_a.markdown_docs
            + summary_a.rust_docs
            + summary_a.typescript_docs
            + summary_a.plaintext_docs,
        1_000
    );
    assert_eq!(summary_a.markdown_docs, 300);
    assert_eq!(summary_a.rust_docs, 300);
    assert_eq!(summary_a.typescript_docs, 200);
    assert_eq!(summary_a.plaintext_docs, 200);
    assert!(summary_a.total_bytes > 1_000_000);
    assert!(summary_a.total_lines > 30_000);

    // Verify clean temp dir removal on drop.
    drop(dir_a);
    assert!(
        !root_a.exists(),
        "temporary knowledge corpus should be deleted cleanly on TempDir drop"
    );
}

#[test]
fn gate7_knowledge_base_1000_docs_passes_budget_and_enforces_failure_limit() {
    // 1. Full 1,000-document hybrid search Gate 7 run against p50 < 200 ms budget.
    let pass_cfg = KnowledgeBenchConfig::default();
    let (pass_gate, pass_detail) =
        run_knowledge_gate(&pass_cfg).expect("Gate 7 1,000-doc benchmark");

    assert_eq!(pass_gate.gate_id, "gate7_knowledge_hybrid_search");
    assert_eq!(pass_detail.doc_count, 1_000);
    assert_eq!(pass_detail.files_indexed, 1_000);
    assert!(pass_detail.chunks_written >= 1_000);
    assert!(pass_detail.index_elapsed_ms > 0.0);
    assert!(pass_detail.index_docs_per_sec > 0.0);
    assert_eq!(
        pass_detail.query_count,
        DEFAULT_KNOWLEDGE_BENCH_QUERIES.len()
    );
    assert_eq!(pass_detail.query_count, 30);
    assert!(
        pass_detail.queries_with_hits >= 25,
        "expected most of the 30 hybrid queries to return cited passages, got {}/{}",
        pass_detail.queries_with_hits,
        pass_detail.query_count
    );
    assert!(pass_detail.total_passages_returned >= pass_detail.queries_with_hits);

    let stats = pass_gate.stats.expect("Gate 7 query latency stats");
    assert_eq!(stats.count, 30);
    assert!(
        stats.p50 < 200.0,
        "Gate 7 p50 latency ({:.3} ms) exceeded 200 ms budget",
        stats.p50
    );
    assert_eq!(
        pass_gate.status,
        GateStatus::Pass,
        "Gate 7 failed unexpectedly: {}",
        pass_gate.notes
    );
    assert!(pass_gate.notes.contains("docs/s"));
    assert!(pass_gate.notes.contains("ms"));

    // 2. Budget failure enforcement: an impossibly tight budget must fail Gate 7.
    let fail_cfg = KnowledgeBenchConfig {
        seed: DEFAULT_SEED,
        doc_count: 40,
        top_k: 5,
        budget_p50_ms: 0.000_1,
    };
    let (fail_gate, _) = run_knowledge_gate(&fail_cfg).expect("Gate 7 failure check");
    assert_eq!(fail_gate.status, GateStatus::Fail);
    assert!(fail_gate.status.is_failure());
}

#[tokio::test]
async fn ci_suite_reports_failure_when_gate7_exceeds_budget() {
    let mut cfg = CiRunConfig::default().with_message_scale(400);
    cfg.arena_tps = 300.0;
    cfg.arena_ttft_ms = 10;
    cfg.arena_tokens_per_column = 30;
    cfg.knowledge_docs = 40;
    cfg.budgets.knowledge_1k_p50_ms = 0.000_1;

    let report = run_ci_suite(&cfg)
        .await
        .expect("run ci suite with tight gate 7 budget");
    assert_eq!(report.gates.len(), 7);
    let gate7 = report
        .gates
        .iter()
        .find(|g| g.gate_id == "gate7_knowledge_hybrid_search")
        .expect("gate 7 present");
    assert_eq!(gate7.status, GateStatus::Fail);
    assert!(
        report.has_failures(),
        "CiSuiteReport::has_failures() must return true when Gate 7 fails (--fail-on-budget)"
    );
}
