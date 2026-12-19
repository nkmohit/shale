//! End-to-end integration tests for `shale-bench`:
//! - Deterministic seed corpus generation & `shale-store` SQLite FTS5 / JSON / ChatGPT exports
//! - 10,000-node branching `ConversationTree` load & depth-1,000 `switch_sibling`
//! - OpenAI-compatible `axum` mock SSE server, burst/jitter 8 ms coalescing, reasoning/tool_calls,
//!   fault injection, and real `shale-providers` + `shale-core::markdown` Arena pipeline
//! - Multi-process child-tree `VmRSS` + `smaps_rollup` `PSS` summation, honest cold-start
//!   verification (no ~50 ms fallback), and exact 13-column CSV schema
//! - Deterministic 7-gate CI benchmark suite runner & Markdown/CSV report generation

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::Value;
use shale_bench::{
    AppRuntimeGateOptions, AppTargetSpec, COMPARE_CSV_HEADER, CacheDropPolicy, CiBudgets,
    CiRunConfig, CompareConfig, CompareDataset, CompareRunMode, DEFAULT_KNOWLEDGE_BENCH_QUERIES,
    DEFAULT_KNOWLEDGE_DOC_COUNT, DEFAULT_SEED, DesktopBudgets, GateStatus, KnowledgeBenchConfig,
    LaunchPhase, MOCK_ARENA_MODELS, MockFaultInjection, MockServerConfig, PortableSeedCorpus,
    ProfileDatasetStatus, SeedConfig, bench_app_runtime_gates_with_binary, bench_headless_ui_gates,
    consume_arena_streams, execute_fts5_search, export_chatgpt_json, export_portable_json,
    format_ci_csv, format_ci_markdown, format_compare_csv, format_compare_markdown,
    generate_knowledge_corpus, generate_single_branching_tree, open_configured_sqlite,
    read_self_rss_kb, run_ci_suite, run_comparison, run_knowledge_gate, seed_sqlite_database,
    spawn_mock_server,
};
use shale_core::{
    ConversationId, ConversationTree, Message, ModelParams, ProviderConfig, ProviderId,
    ProviderKind,
};
use shale_providers::{ChatRequest, LlmProvider, OpenAiProvider, ProviderError};
use shale_store::{MemorySecretStore, SNIPPET_OPEN, Store};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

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

    // 1. Verify `shale_store::Store::open` opens the seeded DB seamlessly with real migrations.
    let store = Store::open(&sqlite_path, Arc::new(MemorySecretStore::new()))
        .expect("shale_store::Store::open must open seeded SQLite cleanly");
    assert_eq!(
        store.schema_version().expect("schema version"),
        shale_store::migrations::latest_version()
    );
    assert!(
        !store.list_folders().expect("list folders").is_empty(),
        "expected seeded folders in shale-store"
    );
    let listed_convs = store.list_conversations().expect("list conversations");
    assert_eq!(listed_convs.len(), 10);
    assert_eq!(store.count_messages().expect("count messages"), 300);

    let mut store_loaded_msgs = 0usize;
    let mut store_saw_branch = false;
    for summary in &listed_convs {
        let tree = store
            .load_tree(summary.id)
            .expect("Store::load_tree on seeded conversation");
        store_loaded_msgs += tree.len();
        if tree.subtree_map().iter().any(|n| n.sibling_count >= 2) {
            store_saw_branch = true;
        }
    }
    assert_eq!(store_loaded_msgs, 300);
    assert!(
        store_saw_branch,
        "expected Store::load_tree to preserve seeded sibling branches"
    );

    let (store_hits, _elapsed_ms) = store
        .search_messages("sqlite checkpoint*", 25)
        .expect("Store::search_messages");
    assert!(
        !store_hits.is_empty(),
        "expected Store::search_messages hits on seeded corpus"
    );
    assert!(
        store_hits.iter().any(|h| h.snippet.contains(SNIPPET_OPEN)),
        "expected shale-store <mark> highlight markers"
    );
    let (safe_store_hits, _) = store
        .search_messages("\"unclosed OR NEAR( foo:bar -baz *", 10)
        .expect("safe Store::search_messages query");
    let _ = safe_store_hits.len();
    drop(store);

    // 2. Verify SQLite WAL mode, row counts, and raw FTS5 search compatibility.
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

    // 3. Verify byte-for-byte determinism across two separate exports.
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

    // 4. Verify ChatGPT export schema & determinism.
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
fn self_rss_probe_returns_nonzero_on_current_platform() {
    let rss_kb = read_self_rss_kb().expect("read_self_rss_kb must succeed on this OS");
    assert!(rss_kb > 0, "expected non-zero self RSS, got {rss_kb} KiB");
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
    let server = spawn_mock_server(MockServerConfig::ephemeral(80.0, 15, 60))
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

    // 3. Verify 4-way concurrent Arena SSE streaming at realistic 80 tok/s through
    //    `shale-providers`' real 8 ms coalescer and `shale-core::markdown` block splitter.
    let model_ids: Vec<&str> = MOCK_ARENA_MODELS.iter().map(|&(id, ..)| id).collect();
    let arena = consume_arena_streams(
        &base_url,
        &model_ids,
        60,
        Duration::from_millis(8),
        DEFAULT_SEED,
    )
    .await
    .expect("4-way arena stream");

    assert_eq!(arena.columns.len(), 4);
    assert_eq!(arena.expected_total_tokens, 240);
    assert_eq!(arena.total_tokens_received, 240);
    assert_eq!(arena.dropped_tokens, 0);
    assert!(arena.exact_content_match);
    assert!(arena.total_markdown_blocks_parsed > 0);
    assert!(
        arena.flush_cpu_stats_ms.p95 < 2.0,
        "flush CPU p95 was {:.3} ms",
        arena.flush_cpu_stats_ms.p95
    );

    for col in &arena.columns {
        assert!(col.saw_done_sentinel);
        assert!(
            col.coalesced_flushes < col.token_chunks_received,
            "expected genuine 8ms coalescing at 80 tok/s (< {} flushes), got {}",
            col.token_chunks_received,
            col.coalesced_flushes
        );
        assert!(
            col.markdown_blocks_parsed > 0,
            "expected incremental Markdown blocks parsed per column"
        );
        assert!(col.content.contains("```rust"));
        assert!(col.content.contains("| Metric "));
        assert!(col.content.contains("µs"));
        assert_eq!(col.usage.map(|u| u.output_tokens), Some(60));
    }

    assert!(server.requests_served() >= 5);
    server.shutdown().await;
}

#[tokio::test]
async fn mock_server_supports_reasoning_tool_calls_and_fault_injection() {
    // 1. Reasoning deltas + incremental tool_calls parsed by real `OpenAiProvider`.
    let mut rich_cfg = MockServerConfig::ephemeral(240.0, 5, 24);
    rich_cfg.emit_reasoning = true;
    rich_cfg.emit_tool_calls = true;
    let rich_server = spawn_mock_server(rich_cfg)
        .await
        .expect("spawn rich mock server");

    let arena = consume_arena_streams(
        &rich_server.base_url_v1(),
        &["shale-mock-gamma"],
        24,
        Duration::from_millis(8),
        DEFAULT_SEED,
    )
    .await
    .expect("consume reasoning + tool_calls stream");
    assert_eq!(arena.columns.len(), 1);
    let col = &arena.columns[0];
    assert!(
        col.reasoning_content
            .as_deref()
            .is_some_and(|r| r.contains("8 ms frame coalescer")),
        "expected streamed reasoning_content deltas"
    );
    assert_eq!(col.tool_calls_received, 1);
    assert!(col.saw_done_sentinel);
    rich_server.shutdown().await;

    // 2. HTTP 429 fault injection -> `ProviderError::RateLimit`.
    let mut cfg_429 = MockServerConfig::ephemeral(240.0, 0, 10);
    cfg_429.fault_injection = MockFaultInjection::Http429;
    let srv_429 = spawn_mock_server(cfg_429).await.expect("spawn 429 server");
    let err_429 = stream_once_expect_err(&srv_429.base_url_v1()).await;
    assert!(
        matches!(err_429, ProviderError::RateLimit { .. }),
        "expected RateLimit error, got {err_429:?}"
    );
    srv_429.shutdown().await;

    // 3. HTTP 500 fault injection -> `ProviderError::Http { status: 500, .. }`.
    let mut cfg_500 = MockServerConfig::ephemeral(240.0, 0, 10);
    cfg_500.fault_injection = MockFaultInjection::Http500;
    let srv_500 = spawn_mock_server(cfg_500).await.expect("spawn 500 server");
    let err_500 = stream_once_expect_err(&srv_500.base_url_v1()).await;
    assert!(
        matches!(err_500, ProviderError::Http { status: 500, .. }),
        "expected HTTP 500 error, got {err_500:?}"
    );
    srv_500.shutdown().await;

    // 4. Mid-stream truncation -> `ProviderError::Truncated`.
    let mut cfg_trunc = MockServerConfig::ephemeral(240.0, 0, 30);
    cfg_trunc.fault_injection = MockFaultInjection::TruncateAfter { after_tokens: 5 };
    let srv_trunc = spawn_mock_server(cfg_trunc)
        .await
        .expect("spawn truncation server");
    let err_trunc = stream_once_expect_err(&srv_trunc.base_url_v1()).await;
    assert!(
        matches!(err_trunc, ProviderError::Truncated(_)),
        "expected Truncated error, got {err_trunc:?}"
    );
    srv_trunc.shutdown().await;
}

async fn stream_once_expect_err(base_url_v1: &str) -> ProviderError {
    let provider_cfg = ProviderConfig {
        id: ProviderId::new(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: "Fault Mock".to_owned(),
        base_url: base_url_v1.to_owned(),
        enabled: true,
        keychain_account: String::new(),
    };
    let provider = OpenAiProvider::new(&provider_cfg, None).expect("build provider");
    let msg = Message::user(ConversationId::new(), None, "trigger fault");
    let req = ChatRequest::new("shale-mock-alpha", vec![msg], ModelParams::default());
    match provider.stream_chat(req, CancellationToken::new()).await {
        Err(err) => err,
        Ok(mut stream) => {
            while let Some(item) = stream.next().await {
                if let Err(err) = item {
                    return err;
                }
            }
            panic!("expected provider error from fault-injected stream");
        }
    }
}

#[cfg(unix)]
#[test]
fn compare_harness_sums_multiprocess_tree_rss_pss_and_emits_exact_csv_schema() {
    use std::os::unix::fs::PermissionsExt;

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
        mode: CompareRunMode::Cold,
        dataset: CompareDataset::None,
        cache_drop: CacheDropPolicy::Never,
        strict: false,
        ..CompareConfig::default()
    };

    let report = run_comparison(&cfg).expect("run comparison");
    assert_eq!(report.summaries.len(), 1);
    assert_eq!(report.summaries[0].runs, 3);
    assert_eq!(report.summaries[0].verified_startup_runs, 3);
    assert!(report.summaries[0].startup_ms.is_some());
    assert_eq!(report.rows.len(), 3);
    assert_eq!(report.skipped_apps.len(), 1);
    assert_eq!(report.skipped_apps[0].0, "nonexistent-desktop-client");

    for (idx, row) in report.rows.iter().enumerate() {
        assert_eq!(row.run_index, idx + 1);
        assert!(row.startup_ms.is_some_and(|ms| ms > 0.0));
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

#[cfg(windows)]
#[test]
fn compare_harness_sums_multiprocess_tree_rss_on_windows() {
    let dir = TempDir::new().expect("tempdir");
    let helper_script = dir.path().join("mock_tree.ps1");

    let script = r#"
param([switch]$Worker, [string]$Mode = "")
if ($Worker) {
    $buf = New-Object byte[] (4 * 1024 * 1024)
    $buf[0] = 0x5A
    $buf[$buf.Length - 1] = 0x5A
    Start-Sleep -Seconds 30
    exit 0
}
$p1 = Start-Process -NoNewWindow -PassThru powershell -ArgumentList "-NoProfile","-NonInteractive","-File",$PSCommandPath,"-Worker"
$p2 = Start-Process -NoNewWindow -PassThru powershell -ArgumentList "-NoProfile","-NonInteractive","-File",$PSCommandPath,"-Worker"
$parentBuf = New-Object byte[] (4 * 1024 * 1024)
$parentBuf[0] = 0xA5
Start-Sleep -Milliseconds 300
if ($env:SHALE_BENCH_READY_FILE) {
    Set-Content -Path $env:SHALE_BENCH_READY_FILE -Value "ready"
}
Start-Sleep -Seconds 30
"#;
    fs::write(&helper_script, script).expect("write powershell helper");

    let ps_exe = std::env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .map(|root| {
            root.join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        })
        .expect("SystemRoot");

    let cfg = CompareConfig {
        apps: vec![AppTargetSpec {
            name: "win-tree-helper".to_owned(),
            binary_override: Some(ps_exe),
            extra_args: vec![
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-File".to_owned(),
                helper_script.to_string_lossy().into_owned(),
                "-Mode".to_owned(),
                "SHALE_BENCH_READY_FILE".to_owned(),
            ],
        }],
        runs: 1,
        settle_ms: 400,
        startup_timeout_ms: 15_000,
        mode: CompareRunMode::Cold,
        dataset: CompareDataset::None,
        cache_drop: CacheDropPolicy::Never,
        strict: true,
        ..CompareConfig::default()
    };

    let report = run_comparison(&cfg).expect("run windows comparison");
    assert_eq!(report.rows.len(), 1);
    let row = &report.rows[0];
    assert!(row.startup_ms.is_some());
    assert!(row.notes.contains("ready-file-signal"));
    assert!(
        row.process_count >= 3,
        "expected parent + 2 PowerShell worker processes, got {}",
        row.process_count
    );
    assert!(row.tree_rss_kb > 0);

    let csv = format_compare_csv(&report);
    let mut lines = csv.lines();
    assert_eq!(lines.next(), Some(COMPARE_CSV_HEADER));
    assert_eq!(lines.count(), 1);

    let md = format_compare_markdown(&report);
    assert!(md.contains("win-tree-helper"));
}

#[cfg(unix)]
#[test]
fn compare_harness_marks_unverified_timeout_instead_of_fabricating_startup() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("tempdir");
    let helper_path = dir.path().join("silent_no_window.py");
    let script = "#!/usr/bin/env python3\nimport time\nwhile True:\n    time.sleep(0.1)\n";
    fs::write(&helper_path, script).expect("write silent helper");
    let mut perms = fs::metadata(&helper_path).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&helper_path, perms).expect("chmod +x");

    let cfg = CompareConfig {
        apps: vec![AppTargetSpec {
            name: "silent-app".to_owned(),
            binary_override: Some(helper_path),
            extra_args: Vec::new(),
        }],
        runs: 1,
        settle_ms: 40,
        startup_timeout_ms: 120,
        mode: CompareRunMode::Cold,
        dataset: CompareDataset::None,
        cache_drop: CacheDropPolicy::Never,
        strict: true,
        ..CompareConfig::default()
    };

    let report = run_comparison(&cfg).expect("run comparison on silent process");
    assert_eq!(report.rows.len(), 1);
    let row = &report.rows[0];
    assert_eq!(
        row.startup_ms, None,
        "must not fabricate a ~50 ms startup timing when neither ready file nor mapped window appeared"
    );
    assert!(
        row.notes.contains("signal=unverified-timeout"),
        "unexpected notes: {}",
        row.notes
    );
    assert!(row.tree_rss_kb > 0);
    assert!(row.process_count >= 1);

    assert_eq!(report.summaries[0].verified_startup_runs, 0);
    assert_eq!(report.summaries[0].startup_ms, None);

    let md = format_compare_markdown(&report);
    assert!(md.contains("unverified"));

    let csv = format_compare_csv(&report);
    let data_line = csv.lines().nth(1).expect("csv row");
    let cols: Vec<&str> = data_line.split(',').collect();
    assert_eq!(cols.len(), 13);
    assert_eq!(
        cols[8], "",
        "startup_ms CSV column must be empty when unverified"
    );
}

#[tokio::test]
async fn ci_suite_executes_all_gates_and_formats_honest_reports() {
    let dir = TempDir::new().expect("tempdir");
    let fake_release_bin = dir.path().join("shale-mock-bin");
    // 1.5 MB dummy binary (< 30 MB budget)
    fs::write(&fake_release_bin, vec![0x7Fu8; 1_500_000]).expect("write mock binary");

    let mut cfg = CiRunConfig::default().with_message_scale(1_200);
    cfg.arena_tps = 160.0;
    cfg.arena_ttft_ms = 10;
    cfg.arena_tokens_per_column = 60;
    cfg.binary_path = Some(fake_release_bin);
    cfg.bench_binary_path = Some(PathBuf::from(env!("CARGO_BIN_EXE_shale-bench")));
    if cfg!(debug_assertions) {
        // This integration test validates end-to-end gate execution and report formatting
        // under parallel `cargo test` debug runs on shared CI runners; strict release budgets
        // are enforced by the dedicated `--release` Performance & Size Gates CI job.
        cfg.budgets.tree_load_10k_p50_ms *= 10.0;
        cfg.budgets.tree_switch_d1000_p50_ms *= 20.0;
        cfg.budgets.fts5_100k_p50_ms *= 10.0;
        cfg.budgets.fts5_100k_p95_ms *= 10.0;
        cfg.budgets.arena_flush_cpu_p95_ms *= 25.0;
        cfg.budgets.knowledge_1k_p50_ms *= 10.0;
        cfg.budgets.knowledge_1k_p95_ms *= 10.0;
        cfg.budgets.scroll_10k_headless_p50_ms *= 4.0;
        cfg.budgets.scroll_10k_headless_p95_ms *= 4.0;
        cfg.budgets.token_to_pixels_p50_ms *= 4.0;
        cfg.budgets.token_to_pixels_p95_ms *= 4.0;
        cfg.budgets.keystroke_to_glyph_p50_ms *= 4.0;
        cfg.budgets.keystroke_to_glyph_p95_ms *= 4.0;
    }

    let report = run_ci_suite(&cfg).await.expect("run ci suite");
    assert_eq!(report.gates.len(), 13);
    for expected_id in [
        "gate7_knowledge_hybrid_search",
        "gate8a_scroll_10k_frame_pacing",
        "gate8b_token_to_pixels",
        "gate8c_keystroke_to_glyph",
        "gate9a_cold_start_first_frame",
        "gate9b_idle_rss",
        "gate9c_idle_cpu",
    ] {
        assert!(
            report.gates.iter().any(|g| g.gate_id == expected_id),
            "expected {expected_id} in CI suite report"
        );
    }

    for gate in &report.gates {
        if gate.gate_id.starts_with("gate9") {
            assert_eq!(
                gate.status,
                GateStatus::Skipped,
                "gate {} should be skipped when enable_app_gates is false",
                gate.gate_id
            );
        } else {
            assert_eq!(
                gate.status,
                GateStatus::Pass,
                "gate {} failed ({gate:?})",
                gate.gate_id
            );
        }
    }
    assert!(!report.has_failures());

    // Verify Gate 2 enforces both p50 and p95 in its budget label.
    let gate2 = report
        .gates
        .iter()
        .find(|g| g.gate_id == "gate2_sqlite_fts5")
        .expect("gate 2 present");
    assert!(
        gate2.budget_label.contains("p50") && gate2.budget_label.contains("p95"),
        "expected Gate 2 to disclose both p50 and p95 budgets, got: {}",
        gate2.budget_label
    );

    // Verify Gate 5 reports explicit headroom tracking.
    let gate5 = report
        .gates
        .iter()
        .find(|g| g.gate_id == "gate5_release_binary_size")
        .expect("gate 5 present");
    assert!(
        gate5.notes.contains("headroom"),
        "expected Gate 5 notes to track binary headroom, got: {}",
        gate5.notes
    );

    // Verify Gate 3 uses consistent MiB units, headless scope labels, and isolated child-process RSS delta.
    let gate3 = report
        .gates
        .iter()
        .find(|g| g.gate_id == "gate3_working_set_rss")
        .expect("gate 3 present");
    assert_eq!(gate3.title, "Store Working-Set RSS (Headless)");
    assert_eq!(gate3.unit, "MiB");
    assert_eq!(gate3.budget_label, "< 250 MiB");
    assert!(
        gate3.workload.contains("Store::load_tree"),
        "expected Gate 3 workload to disclose headless Store::load_tree scope, got: {}",
        gate3.workload
    );
    assert!(
        gate3.notes.contains("isolated child process"),
        "expected Gate 3 to execute in isolated child process, got: {}",
        gate3.notes
    );
    assert!(
        gate3.notes.contains("not full GUI app RAM"),
        "expected Gate 3 notes to distinguish library RSS from full GUI RAM, got: {}",
        gate3.notes
    );
    assert!(
        !gate3.notes.contains("working-set delta +0.0 MiB"),
        "expected positive working-set RSS delta without Gate 2 carryover, got: {}",
        gate3.notes
    );

    // Verify Gate 4 genuinely coalesced bursts, parsed Markdown blocks, and labels dropped tokens honestly.
    let gate4 = report
        .gates
        .iter()
        .find(|g| g.gate_id == "gate4_arena_4way_sse")
        .expect("gate 4 present");
    assert_eq!(
        gate4.title,
        "4-Way Arena Flush CPU, Tokens Dropped (Headless)"
    );
    assert!(
        gate4.budget_label.contains("0 dropped tokens"),
        "expected Gate 4 budget label to specify dropped tokens, got: {}",
        gate4.budget_label
    );
    assert!(
        gate4
            .notes
            .contains("does not measure token-to-pixel or dropped frames"),
        "expected Gate 4 notes to clarify it does not measure token-to-pixel or dropped frames, got: {}",
        gate4.notes
    );
    assert!(report.arena_detail.total_flushes < report.arena_detail.total_tokens_received);
    assert!(report.arena_detail.total_markdown_blocks_parsed > 0);

    let md = format_ci_markdown(&report);
    assert!(md.contains("# Shale Performance Benchmarks"));
    assert!(md.contains("Host & Build Environment Disclosure"));
    assert!(md.contains("Measurement Scope:"));
    assert!(md.contains("Deterministic Headless CI Gates"));
    assert!(md.contains("Store Working-Set RSS (Headless)"));
    assert!(md.contains("4-Way Arena Flush CPU, Tokens Dropped (Headless)"));
    assert!(md.contains("Methodology & Scope Notes"));
    assert!(md.contains("Knowledge Base Hybrid Search"));
    assert!(md.contains("10k Scroll Frame Pacing"));
    assert!(md.contains("Token Arrival to Pixels"));
    assert!(md.contains("Keystroke to Glyph"));
    assert!(md.contains("Idle CPU (Background)"));
    assert!(md.contains("Local Knowledge Base Indexing & Hybrid Search Telemetry"));
    assert!(md.contains("docs/sec"));
    assert!(md.contains("Unmeasured Full-GUI Desktop & Cross-Application Targets"));
    assert!(md.contains("Not yet measured"));
    assert!(md.contains("Run `shale-bench compare` on target hardware"));
    assert!(
        !md.to_ascii_lowercase().contains("120 fps"),
        "generated BENCHMARKS.md must not claim unmeasured 120 FPS"
    );

    let csv = format_ci_csv(&report);
    assert_eq!(csv.lines().count(), 14); // header + 13 gates
    assert!(csv.contains("gate7_knowledge_hybrid_search"));
    assert!(csv.contains("gate8a_scroll_10k_frame_pacing"));
    assert!(csv.contains("gate8b_token_to_pixels"));
    assert!(csv.contains("gate8c_keystroke_to_glyph"));
    assert!(csv.contains("gate9a_cold_start_first_frame"));
    assert!(csv.contains("gate9b_idle_rss"));
    assert!(csv.contains("gate9c_idle_cpu"));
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

    // 2. Budget failure enforcement: a p50 failure must fail Gate 7 while still reporting
    //    both p50 and p95 in `budget_label` and `budget_p95_ms` in `budget_limit`.
    let fail_p50_cfg = KnowledgeBenchConfig {
        seed: DEFAULT_SEED,
        doc_count: 40,
        top_k: 5,
        budget_p50_ms: 0.000_1,
        budget_p95_ms: 250.0,
    };
    let (fail_p50_gate, _) = run_knowledge_gate(&fail_p50_cfg).expect("Gate 7 p50 failure check");
    assert_eq!(fail_p50_gate.status, GateStatus::Fail);
    assert!(fail_p50_gate.status.is_failure());
    assert_eq!(fail_p50_gate.budget_label, "p50 < 0.0 ms & p95 < 250.0 ms");
    assert!((fail_p50_gate.budget_limit - 250.0).abs() < f64::EPSILON);

    // 3. Tail latency enforcement: a p95-only failure must also fail Gate 7.
    let fail_p95_cfg = KnowledgeBenchConfig {
        seed: DEFAULT_SEED,
        doc_count: 40,
        top_k: 5,
        budget_p50_ms: 5_000.0,
        budget_p95_ms: 0.000_1,
    };
    let (fail_p95_gate, _) = run_knowledge_gate(&fail_p95_cfg).expect("Gate 7 p95 failure check");
    assert_eq!(fail_p95_gate.status, GateStatus::Fail);
    assert_eq!(fail_p95_gate.budget_label, "p50 < 5000.0 ms & p95 < 0.0 ms");
    assert!((fail_p95_gate.budget_limit - 0.000_1).abs() < f64::EPSILON);
}

#[tokio::test]
async fn ci_suite_reports_failure_when_gate7_exceeds_budget() {
    let mut cfg = CiRunConfig::default().with_message_scale(400);
    cfg.arena_tps = 300.0;
    cfg.arena_ttft_ms = 10;
    cfg.arena_tokens_per_column = 30;
    cfg.knowledge_docs = 40;
    cfg.budgets.knowledge_1k_p50_ms = 0.000_1;
    cfg.bench_binary_path = Some(PathBuf::from(env!("CARGO_BIN_EXE_shale-bench")));

    let report = run_ci_suite(&cfg)
        .await
        .expect("run ci suite with tight gate 7 budget");
    assert_eq!(report.gates.len(), 13);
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

#[test]
fn readme_and_benchmarks_disclose_headless_scope_and_unmeasured_gui_metrics() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let readme = fs::read_to_string(repo_root.join("README.md")).expect("read README.md");
    let benchmarks =
        fs::read_to_string(repo_root.join("BENCHMARKS.md")).expect("read BENCHMARKS.md");

    for (name, doc) in [("README.md", &readme), ("BENCHMARKS.md", &benchmarks)] {
        assert!(
            !doc.to_ascii_lowercase().contains("120 fps"),
            "{name} must not claim unmeasured 120 FPS"
        );
        assert!(
            doc.contains("Store Working-Set RSS (Headless)"),
            "{name} must label Gate 3 as headless store working-set RSS"
        );
        assert!(
            doc.contains("4-Way Arena Flush CPU, Tokens Dropped (Headless)"),
            "{name} must label Gate 4 as headless Arena flush CPU and dropped tokens"
        );
        assert!(
            doc.contains("not yet measured"),
            "{name} must explicitly disclose unmeasured full-GUI metrics"
        );
        assert!(
            doc.contains("Lavapipe"),
            "{name} must disclose the Lavapipe software-Vulkan VM host"
        );
    }

    assert!(
        readme.contains("Measurement scope:"),
        "README.md must include an explicit measurement scope note under the benchmark table"
    );
    assert!(
        benchmarks.contains("Methodology & Scope Notes"),
        "BENCHMARKS.md must include Methodology & Scope Notes"
    );
    assert!(
        benchmarks.contains("Unmeasured Full-GUI Desktop & Cross-Application Targets"),
        "BENCHMARKS.md must separate unmeasured full-GUI targets in Section 4"
    );
}

#[cfg(unix)]
#[test]
fn compare_harness_uses_shale_ready_file_and_isolated_db_without_extra_args() {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("tempdir");
    let mock_shale = dir.path().join("mock_shale.py");
    let script = r#"#!/usr/bin/env python3
import os
import sys
import time

if "--version" in sys.argv:
    print("shale 0.1.0-mock")
    sys.exit(0)

if "--db" not in sys.argv:
    sys.exit(3)

db_idx = sys.argv.index("--db")
if db_idx + 1 >= len(sys.argv) or not sys.argv[db_idx + 1].endswith("shale.db"):
    sys.exit(4)

ready_file = os.environ.get("SHALE_BENCH_READY_FILE")
if not ready_file:
    sys.exit(5)

time.sleep(0.02)
with open(ready_file, "w", encoding="utf-8") as f:
    f.write("ready\n")

while True:
    time.sleep(0.1)
"#;
    fs::write(&mock_shale, script).expect("write mock shale");
    let mut perms = fs::metadata(&mock_shale).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_shale, perms).expect("chmod +x");

    let cfg = CompareConfig {
        apps: vec![AppTargetSpec {
            name: "shale".to_owned(),
            binary_override: Some(mock_shale),
            extra_args: Vec::new(),
        }],
        runs: 2,
        settle_ms: 40,
        startup_timeout_ms: 5_000,
        mode: CompareRunMode::Cold,
        dataset: CompareDataset::None,
        seed: DEFAULT_SEED,
        cache_drop: CacheDropPolicy::Never,
        app_profiles: HashMap::new(),
        strict: true,
    };

    let report = run_comparison(&cfg).expect("run shale comparison");
    assert_eq!(report.summaries.len(), 1);
    assert_eq!(report.summaries[0].verified_startup_runs, 2);
    assert_eq!(report.summaries[0].info.version, "shale 0.1.0-mock");
    assert_eq!(report.rows.len(), 2);
    for row in &report.rows {
        assert!(row.startup_ms.is_some_and(|ms| ms >= 15.0));
        assert!(
            row.notes.contains("signal=ready-file-signal"),
            "expected ready-file-signal, got: {}",
            row.notes
        );
    }
}

#[cfg(unix)]
#[test]
fn compare_harness_loads_seeded_profiles_and_reports_cold_vs_warm_side_by_side() {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("tempdir");

    // 1. Mock Shale binary: verifies `--db <path>` points to a real seeded SQLite DB with 60
    //    messages (not empty), verifies warm runs reuse the same DB path across runs while cold
    //    runs get distinct directories, and writes `SHALE_BENCH_READY_FILE`.
    let shale_mock = dir.path().join("mock_shale.py");
    let launch_log = dir.path().join("shale_launch_log.txt");
    let shale_script = format!(
        r#"#!/usr/bin/env python3
import os
import sqlite3
import sys
import time

args = sys.argv[1:]
db_path = None
for i, arg in enumerate(args):
    if arg == "--db" and i + 1 < len(args):
        db_path = args[i + 1]
    elif arg.startswith("--db="):
        db_path = arg.split("=", 1)[1]

if not db_path or not os.path.isfile(db_path):
    sys.exit(11)

conn = sqlite3.connect(db_path)
msg_count = conn.execute("SELECT COUNT(*) FROM messages").fetchone()[0]
conn.close()
if msg_count != 60:
    sys.exit(12)

phase = os.environ.get("SHALE_BENCH_PHASE", "")
if phase not in ("cold", "warm"):
    sys.exit(13)

# Record a warm-run marker inside the DB directory so we can verify cold isolation vs warm reuse.
marker = os.path.join(os.path.dirname(db_path), "launch_count.txt")
count = 0
if os.path.isfile(marker):
    with open(marker, "r", encoding="utf-8") as f:
        count = int(f.read().strip() or "0")
if phase == "cold" and count != 0:
    sys.exit(14)
with open(marker, "w", encoding="utf-8") as f:
    f.write(str(count + 1))
with open({launch_log:?}, "a", encoding="utf-8") as f:
    f.write(f"{{phase}}:{{count}}\n")

ready_file = os.environ.get("SHALE_BENCH_READY_FILE")
if ready_file:
    with open(ready_file, "w", encoding="utf-8") as f:
        f.write("ready\n")

while True:
    time.sleep(0.1)
"#,
        launch_log = launch_log.to_string_lossy()
    );
    fs::write(&shale_mock, shale_script).expect("write mock shale");
    let mut perms = fs::metadata(&shale_mock).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&shale_mock, perms).expect("chmod +x");

    // 2. Mock Electron app (`cherry-studio`): verifies `--user-data-dir=...` contains the cloned
    //    pre-imported profile data AND `SHALE_BENCH_DATASET_CHATGPT_JSON` exists.
    let preimported_profile = dir.path().join("cherry_preimported");
    fs::create_dir_all(preimported_profile.join("IndexedDB")).expect("create preimported dir");
    fs::write(
        preimported_profile.join("IndexedDB").join("corpus.bin"),
        b"seeded-60-msgs",
    )
    .expect("write preimported file");

    let electron_mock = dir.path().join("mock_cherry.py");
    let electron_script = r#"#!/usr/bin/env python3
import os
import sys
import time

user_data = None
for arg in sys.argv[1:]:
    if arg.startswith("--user-data-dir="):
        user_data = arg.split("=", 1)[1]

if not user_data:
    sys.exit(21)

marker = os.path.join(user_data, "IndexedDB", "corpus.bin")
if not os.path.isfile(marker):
    sys.exit(22)

cg_export = os.environ.get("SHALE_BENCH_DATASET_CHATGPT_JSON", "")
if not cg_export or not os.path.isfile(cg_export):
    sys.exit(23)

ready_file = os.environ.get("SHALE_BENCH_READY_FILE")
if ready_file:
    with open(ready_file, "w", encoding="utf-8") as f:
        f.write("ready\n")

while True:
    time.sleep(0.1)
"#;
    fs::write(&electron_mock, electron_script).expect("write mock electron");
    let mut e_perms = fs::metadata(&electron_mock)
        .expect("metadata")
        .permissions();
    e_perms.set_mode(0o755);
    fs::set_permissions(&electron_mock, e_perms).expect("chmod +x");

    let mut app_profiles = HashMap::new();
    app_profiles.insert("cherry-studio".to_owned(), preimported_profile);

    let cfg = CompareConfig {
        apps: vec![
            AppTargetSpec {
                name: "shale".to_owned(),
                binary_override: Some(shale_mock),
                extra_args: Vec::new(),
            },
            AppTargetSpec {
                name: "cherry-studio".to_owned(),
                binary_override: Some(electron_mock),
                extra_args: vec!["--use-SHALE_BENCH_READY_FILE".to_owned()],
            },
        ],
        runs: 2,
        settle_ms: 40,
        startup_timeout_ms: 5_000,
        mode: CompareRunMode::Both,
        dataset: CompareDataset::Custom {
            total_messages: 60,
            messages_per_conversation: 15,
        },
        seed: DEFAULT_SEED,
        cache_drop: CacheDropPolicy::Auto,
        app_profiles,
        strict: true,
    };

    let report = run_comparison(&cfg).expect("run seeded cold+warm comparison");
    let observed_launches: Vec<String> = fs::read_to_string(&launch_log)
        .expect("read shale launch log")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        observed_launches,
        vec!["cold:0", "cold:0", "warm:0", "warm:1"],
        "cold runs must use fresh isolated profiles (count=0) and warm runs must reuse the profile (count increments)"
    );
    assert_eq!(report.mode, CompareRunMode::Both);
    assert_eq!(report.dataset_conversations, Some(4));
    assert_eq!(report.dataset_messages, Some(60));
    assert_eq!(report.summaries.len(), 2);
    assert_eq!(report.rows.len(), 8); // 2 apps * 2 phases * 2 runs

    let shale_sum = &report.summaries[0];
    assert_eq!(shale_sum.info.name, "shale");
    assert_eq!(shale_sum.dataset_status, ProfileDatasetStatus::SeededSqlite);
    assert_eq!(shale_sum.runs, 4);
    assert_eq!(shale_sum.verified_startup_runs, 4);
    let shale_cold = shale_sum.cold.as_ref().expect("shale cold stats");
    let shale_warm = shale_sum.warm.as_ref().expect("shale warm stats");
    assert_eq!(shale_cold.phase, LaunchPhase::Cold);
    assert_eq!(shale_warm.phase, LaunchPhase::Warm);
    assert_eq!(shale_cold.runs, 2);
    assert_eq!(shale_warm.runs, 2);
    assert!(shale_cold.startup_ms.is_some());
    assert!(shale_warm.startup_ms.is_some());

    let cherry_sum = &report.summaries[1];
    assert_eq!(cherry_sum.info.name, "cherry-studio");
    assert!(matches!(
        cherry_sum.dataset_status,
        ProfileDatasetStatus::SeededProfileDir(_)
    ));
    assert!(cherry_sum.cold.is_some());
    assert!(cherry_sum.warm.is_some());

    // Verify CSV preserves the exact 13-column schema and encodes phase + dataset in notes.
    let csv = format_compare_csv(&report);
    let csv_lines: Vec<&str> = csv.lines().collect();
    assert_eq!(csv_lines.first().copied(), Some(COMPARE_CSV_HEADER));
    assert_eq!(csv_lines.len(), 9); // header + 8 rows
    assert!(csv.contains("phase=cold;"));
    assert!(csv.contains("phase=warm;"));
    assert!(csv.contains("dataset=seeded-sqlite;"));
    assert!(csv.contains("dataset=seeded-profile-dir;"));

    // Verify Markdown reports side-by-side Cold vs Warm columns, dataset metadata, and import guide.
    let md = format_compare_markdown(&report);
    assert!(md.contains("Side-by-Side Cold vs Warm Summary"));
    assert!(md.contains("Cold Startup p50 / p95 (ms)"));
    assert!(md.contains("Warm Startup p50 / p95 (ms)"));
    assert!(md.contains("60 msgs"));
    assert!(md.contains("OS Page-Cache Drop"));
    assert!(md.contains("Seeded Dataset & Electron App Import Protocol"));
    assert!(md.contains("seeded SQLite"));
    assert!(md.contains("pre-imported profile"));
}

#[tokio::test]
async fn fts5_gate_enforces_p95_budget_failure() {
    let mut cfg = CiRunConfig::default().with_message_scale(400);
    cfg.arena_tps = 300.0;
    cfg.arena_ttft_ms = 10;
    cfg.arena_tokens_per_column = 30;
    cfg.knowledge_docs = 40;
    cfg.budgets.fts5_100k_p50_ms = 5_000.0;
    cfg.budgets.fts5_100k_p95_ms = 0.000_1;
    cfg.bench_binary_path = Some(PathBuf::from(env!("CARGO_BIN_EXE_shale-bench")));

    let report = run_ci_suite(&cfg)
        .await
        .expect("run ci suite with tight FTS5 p95 budget");
    let gate2 = report
        .gates
        .iter()
        .find(|g| g.gate_id == "gate2_sqlite_fts5")
        .expect("gate 2 present");
    assert_eq!(
        gate2.status,
        GateStatus::Fail,
        "Gate 2 must fail when p95 exceeds budget even if p50 passes"
    );
    assert!(report.has_failures());
}

#[test]
fn headless_ui_gates_measure_scroll_token_and_keystroke_and_enforce_p95() {
    let mut cfg = CiRunConfig {
        ui_scroll_steps: 8,
        ui_token_samples: 8,
        ui_keystroke_samples: 8,
        ..Default::default()
    };

    let gates = bench_headless_ui_gates(&cfg).expect("run headless UI gates");
    assert_eq!(gates.len(), 3);
    assert_eq!(gates[0].gate_id, "gate8a_scroll_10k_frame_pacing");
    assert_eq!(gates[1].gate_id, "gate8b_token_to_pixels");
    assert_eq!(gates[2].gate_id, "gate8c_keystroke_to_glyph");

    for gate in &gates {
        let stats = gate
            .stats
            .expect("headless UI gate must produce real latency samples");
        assert_eq!(stats.count, 8);
        assert!(stats.p50 > 0.0 && stats.p95 >= stats.p50);
        assert!(
            gate.notes.contains("headless GPUI"),
            "gate {} must disclose headless GPUI proxy caveat: {}",
            gate.gate_id,
            gate.notes
        );
    }

    // Tightening p95 budgets to an impossible ceiling must fail all 3 gates.
    cfg.budgets.scroll_10k_headless_p50_ms = 10_000.0;
    cfg.budgets.scroll_10k_headless_p95_ms = 0.000_1;
    cfg.budgets.token_to_pixels_p50_ms = 10_000.0;
    cfg.budgets.token_to_pixels_p95_ms = 0.000_1;
    cfg.budgets.keystroke_to_glyph_p50_ms = 10_000.0;
    cfg.budgets.keystroke_to_glyph_p95_ms = 0.000_1;

    let fail_gates = bench_headless_ui_gates(&cfg).expect("run tight headless UI gates");
    for gate in &fail_gates {
        assert_eq!(
            gate.status,
            GateStatus::Fail,
            "gate {} must fail when p95 exceeds budget",
            gate.gate_id
        );
    }
}

#[cfg(target_os = "windows")]
const MOCK_APP_STARTUP_TIMEOUT_MS: u64 = 20_000;
#[cfg(not(target_os = "windows"))]
const MOCK_APP_STARTUP_TIMEOUT_MS: u64 = 5_000;

#[cfg(target_os = "windows")]
fn windows_cmd_exe() -> PathBuf {
    std::env::var_os("ComSpec")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("cmd.exe"))
}

#[test]
fn app_runtime_gates_measure_cold_start_idle_rss_and_idle_cpu_with_mock_binary() {
    let dir = TempDir::new().expect("tempdir");

    #[cfg(not(target_os = "windows"))]
    let (binary, extra_args) = {
        let script = dir.path().join("mock_shale.py");
        fs::write(
            &script,
            r#"import os, time
rf = os.environ.get("SHALE_BENCH_READY_FILE")
if rf:
    with open(rf, "w", encoding="utf-8") as f:
        f.write("ready\n")
time.sleep(10)
"#,
        )
        .expect("write mock python script");
        (
            PathBuf::from("python3"),
            vec![script.to_string_lossy().into_owned()],
        )
    };

    #[cfg(target_os = "windows")]
    let (binary, extra_args) = {
        let script = dir.path().join("mock_shale.cmd");
        fs::write(
            &script,
            "@echo off\r\n\
             if defined SHALE_BENCH_READY_FILE echo ready>\"%SHALE_BENCH_READY_FILE%\"\r\n\
             ping -n 31 127.0.0.1 >nul\r\n",
        )
        .expect("write mock cmd script");
        (
            windows_cmd_exe(),
            vec![
                "/D".to_owned(),
                "/C".to_owned(),
                script.to_string_lossy().into_owned(),
            ],
        )
    };

    let opts = AppRuntimeGateOptions {
        runs: 2,
        settle_ms: 150,
        idle_cpu_window_ms: 350,
        startup_timeout_ms: MOCK_APP_STARTUP_TIMEOUT_MS,
        pass_db_flag: false,
        extra_args,
        software_rasterizer: true,
    };

    let mut budgets = CiBudgets {
        cold_start_headless_p50_ms: MOCK_APP_STARTUP_TIMEOUT_MS as f64,
        idle_rss_headless_p50_mib: 512.0,
        idle_cpu_p50_pct: 25.0,
        idle_cpu_p95_pct: 50.0,
        ..Default::default()
    };

    let gates =
        bench_app_runtime_gates_with_binary(&binary, &opts, &budgets, &DesktopBudgets::default())
            .expect("run app runtime gates with mock binary");
    assert_eq!(gates.len(), 3);
    assert_eq!(gates[0].gate_id, "gate9a_cold_start_first_frame");
    assert_eq!(gates[1].gate_id, "gate9b_idle_rss");
    assert_eq!(gates[2].gate_id, "gate9c_idle_cpu");

    for gate in &gates {
        assert_eq!(
            gate.status,
            GateStatus::Pass,
            "gate {} failed: {}",
            gate.gate_id,
            gate.notes
        );
        let stats = gate.stats.expect("app gate must have stats");
        assert_eq!(stats.count, 2);
    }
    assert!(gates[0].notes.contains("SHALE_BENCH_READY_FILE"));
    assert!(gates[0].notes.contains("Xvfb/Lavapipe"));
    assert!(gates[1].notes.contains("Mesa/LLVM"));

    // Tightening cold-start budget must fail Gate 9a.
    budgets.cold_start_headless_p50_ms = 0.000_1;
    let tight_gates =
        bench_app_runtime_gates_with_binary(&binary, &opts, &budgets, &DesktopBudgets::default())
            .expect("run tight app runtime gates");
    assert_eq!(tight_gates[0].status, GateStatus::Fail);
}

#[test]
fn budget_docs_match_release_ci_proxy_ceilings_and_desktop_targets() {
    use shale_bench::budgets::{
        RELEASE_KEYSTROKE_TO_GLYPH_P50_MS, RELEASE_KEYSTROKE_TO_GLYPH_P95_MS,
        RELEASE_SCROLL_10K_HEADLESS_P50_MS, RELEASE_SCROLL_10K_HEADLESS_P95_MS,
        RELEASE_TOKEN_TO_PIXELS_P50_MS, RELEASE_TOKEN_TO_PIXELS_P95_MS,
    };

    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let desktop = DesktopBudgets::default();

    let expected_scroll = format!(
        "`p50 < {:.1} ms`, `p95 < {:.1} ms` hardware; `p50 < {:.1} ms`, `p95 < {:.1} ms` release headless CI proxy",
        desktop.scroll_frame_p50_ms,
        desktop.scroll_frame_p95_ms,
        RELEASE_SCROLL_10K_HEADLESS_P50_MS,
        RELEASE_SCROLL_10K_HEADLESS_P95_MS
    );
    let expected_token = format!(
        "`p95 < {:.1} ms` hardware; `p50 < {:.1} ms`, `p95 < {:.1} ms` release headless CI proxy",
        desktop.token_to_pixels_p95_ms,
        RELEASE_TOKEN_TO_PIXELS_P50_MS,
        RELEASE_TOKEN_TO_PIXELS_P95_MS
    );
    let expected_keystroke = format!(
        "`p95 < {:.1} ms` hardware (`p50 < {:.1} ms`, `p95 < {:.1} ms` release headless CI proxy)",
        desktop.keystroke_to_glyph_p95_ms,
        RELEASE_KEYSTROKE_TO_GLYPH_P50_MS,
        RELEASE_KEYSTROKE_TO_GLYPH_P95_MS
    );

    for rel_path in ["AGENTS.md", "docs/ARCHITECTURE.md"] {
        let doc = fs::read_to_string(workspace_root.join(rel_path))
            .unwrap_or_else(|e| panic!("failed to read {rel_path}: {e}"));
        assert!(
            doc.contains(&expected_scroll),
            "{rel_path} must document scroll budgets: {expected_scroll}"
        );
        assert!(
            doc.contains(&expected_token),
            "{rel_path} must document token-to-pixels budgets: {expected_token}"
        );
        assert!(
            doc.contains(&expected_keystroke),
            "{rel_path} must document keystroke-to-glyph budgets: {expected_keystroke}"
        );
    }
}

#[test]
fn app_runtime_gates_fail_all_gates_on_startup_timeout_without_sleeping_settle() {
    #[cfg(not(target_os = "windows"))]
    let (_dir, binary, extra_args) = {
        let dir = TempDir::new().expect("tempdir");
        let script = dir.path().join("mock_hung.py");
        fs::write(&script, "import time\ntime.sleep(30)\n").expect("write mock hung script");
        (
            dir,
            PathBuf::from("python3"),
            vec![script.to_string_lossy().into_owned()],
        )
    };

    #[cfg(target_os = "windows")]
    let (binary, extra_args) = (
        PathBuf::from("ping"),
        vec!["-n".to_owned(), "31".to_owned(), "127.0.0.1".to_owned()],
    );

    let opts = AppRuntimeGateOptions {
        runs: 2,
        settle_ms: 6_000,
        idle_cpu_window_ms: 6_000,
        startup_timeout_ms: 120,
        pass_db_flag: false,
        extra_args,
        software_rasterizer: true,
    };

    let budgets = CiBudgets {
        cold_start_headless_p50_ms: 10_000.0,
        idle_rss_headless_p50_mib: 4_096.0,
        idle_cpu_p50_pct: 100.0,
        idle_cpu_p95_pct: 100.0,
        ..Default::default()
    };

    let t0 = std::time::Instant::now();
    let gates =
        bench_app_runtime_gates_with_binary(&binary, &opts, &budgets, &DesktopBudgets::default())
            .expect("run app runtime gates with hung mock binary");
    let elapsed = t0.elapsed();

    assert!(
        elapsed.as_secs_f64() < 10.0,
        "timeout path must terminate immediately without waiting settle_ms + idle_cpu_window_ms (12s/run); took {:.2}s",
        elapsed.as_secs_f64()
    );
    assert_eq!(gates.len(), 3);
    for gate in &gates {
        assert_eq!(
            gate.status,
            GateStatus::Fail,
            "gate {} must FAIL when SHALE_BENCH_READY_FILE is missed, got notes: {}",
            gate.gate_id,
            gate.notes
        );
        assert!(
            gate.stats.is_none(),
            "gate {} must not record bogus samples on missed startup",
            gate.gate_id
        );
    }
}

#[test]
fn app_runtime_gates_fail_9b_and_9c_on_partial_crash_after_ready() {
    let dir = TempDir::new().expect("tempdir");
    let counter_file = dir.path().join("run_count.txt");

    #[cfg(not(target_os = "windows"))]
    let (binary, extra_args) = {
        let script = dir.path().join("mock_flaky.py");
        fs::write(
            &script,
            r#"import os, sys, time
counter_path = sys.argv[1]
count = 0
if os.path.exists(counter_path):
    with open(counter_path, "r", encoding="utf-8") as f:
        count = int(f.read().strip() or "0")
count += 1
with open(counter_path, "w", encoding="utf-8") as f:
    f.write(str(count))
rf = os.environ.get("SHALE_BENCH_READY_FILE")
if rf:
    with open(rf, "w", encoding="utf-8") as f:
        f.write("ready\n")
if count == 1:
    time.sleep(10)
"#,
        )
        .expect("write mock flaky script");
        (
            PathBuf::from("python3"),
            vec![
                script.to_string_lossy().into_owned(),
                counter_file.to_string_lossy().into_owned(),
            ],
        )
    };

    #[cfg(target_os = "windows")]
    let (binary, extra_args) = {
        let script = dir.path().join("mock_flaky.cmd");
        let counter_escaped = counter_file.to_string_lossy().replace('%', "%%");
        fs::write(
            &script,
            format!(
                "@echo off\r\n\
                 if exist \"{counter_escaped}\" goto crash_after_ready\r\n\
                 echo seen>\"{counter_escaped}\"\r\n\
                 if defined SHALE_BENCH_READY_FILE echo ready>\"%SHALE_BENCH_READY_FILE%\"\r\n\
                 ping -n 31 127.0.0.1 >nul\r\n\
                 exit /b 0\r\n\
                 :crash_after_ready\r\n\
                 if defined SHALE_BENCH_READY_FILE echo ready>\"%SHALE_BENCH_READY_FILE%\"\r\n\
                 exit /b 0\r\n"
            ),
        )
        .expect("write mock flaky cmd script");
        (
            windows_cmd_exe(),
            vec![
                "/D".to_owned(),
                "/C".to_owned(),
                script.to_string_lossy().into_owned(),
            ],
        )
    };

    let opts = AppRuntimeGateOptions {
        runs: 2,
        settle_ms: 250,
        idle_cpu_window_ms: 250,
        startup_timeout_ms: MOCK_APP_STARTUP_TIMEOUT_MS,
        pass_db_flag: false,
        extra_args,
        software_rasterizer: true,
    };

    let budgets = CiBudgets {
        cold_start_headless_p50_ms: MOCK_APP_STARTUP_TIMEOUT_MS as f64,
        idle_rss_headless_p50_mib: 4_096.0,
        idle_cpu_p50_pct: 100.0,
        idle_cpu_p95_pct: 100.0,
        ..Default::default()
    };

    let gates =
        bench_app_runtime_gates_with_binary(&binary, &opts, &budgets, &DesktopBudgets::default())
            .expect("run app runtime gates with partial-crash mock binary");
    assert_eq!(gates.len(), 3);
    assert_eq!(
        gates[0].status,
        GateStatus::Pass,
        "Gate 9a should pass when all runs reached SHALE_BENCH_READY_FILE: {}",
        gates[0].notes
    );
    assert_eq!(
        gates[1].status,
        GateStatus::Fail,
        "Gate 9b must FAIL when only 1/2 runs survived settle window: {}",
        gates[1].notes
    );
    assert_eq!(
        gates[2].status,
        GateStatus::Fail,
        "Gate 9c must FAIL when only 1/2 runs survived idle CPU window: {}",
        gates[2].notes
    );
}
