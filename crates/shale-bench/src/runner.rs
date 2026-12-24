//! Deterministic CI benchmark runner, budget verification, and `BENCHMARKS.md` / CSV reporting.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufReader, Write as IoWrite};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use flate2::{Compression, write::GzEncoder};
use serde::{Deserialize, Serialize};
use shale_core::ConversationTree;
use tempfile::TempDir;

use crate::budgets::{
    CiBudgets, DesktopBudgets, GateMeasurement, GateStatus, LatencyBucket, worst_bucket,
};
use crate::corpus::fts5_query_buckets;
use crate::hardware::{HardwareInfo, read_self_pss_kb, read_self_rss_kb};
use crate::html_export::bench_html_export;
use crate::knowledge::{
    DEFAULT_KNOWLEDGE_DOC_COUNT, DEFAULT_KNOWLEDGE_TOP_K, KnowledgeBenchConfig,
    KnowledgeBenchDetail, run_knowledge_gate,
};
use crate::mock_server::{
    ArenaThroughputReport, MOCK_ARENA_MODELS, MockServerConfig, consume_arena_streams,
    spawn_mock_server,
};
use crate::seed::{
    DEFAULT_SEED, SeedConfig, generate_single_branching_tree, open_shale_store,
    seed_sqlite_database,
};
use crate::stats::{SummaryStats, csv_escape, fastest_per_sample};
use crate::ui_gates::{bench_app_runtime_gates, bench_headless_ui_gates};

/// Configuration for `shale-bench ci`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CiRunConfig {
    pub seed: u64,
    /// Node count for Gate 1 (`ConversationTree` load & sibling switch). Default: `10,000`.
    pub tree_messages: usize,
    /// Required depth for Gate 1b `switch_sibling` measurement. Default: `1,000`.
    pub tree_switch_depth: usize,
    /// Message count for Gate 2 (`SQLite FTS5 Search`). Default: `100,000`.
    pub fts_messages: usize,
    /// Messages per conversation for Gate 2 FTS5 seeding. Default: `50` (`2,000 × 50 = 100,000`).
    pub fts_messages_per_chat: usize,
    /// Number of loaded conversations in Gate 3 working-set memory test. Default: `50`.
    pub working_set_chats: usize,
    /// Messages per conversation in Gate 3 working-set memory test. Default: `500` (`50 × 500 = 25,000`).
    pub working_set_messages_per_chat: usize,
    /// Stream rate per column in Gate 4 4-way Arena SSE test. Default: `80.0` tok/s.
    pub arena_tps: f64,
    /// Simulated TTFT in ms for Gate 4 mock SSE server. Default: `40` ms.
    pub arena_ttft_ms: u64,
    /// Streamed tokens per Arena column in Gate 4. Default: `200` (`4 × 200 = 800` tokens).
    pub arena_tokens_per_column: usize,
    /// Optional explicit path to the stripped release binary for Gate 5 and Gate 9.
    pub binary_path: Option<PathBuf>,
    /// Optional explicit path to the `shale-bench` binary for Gate 3's isolated working-set probe.
    #[serde(default)]
    pub bench_binary_path: Option<PathBuf>,
    /// Fail Gate 5 if the release binary is missing rather than marking it `SKIPPED`.
    pub require_binary: bool,
    /// Local document count for Gate 7 (`Knowledge Base Hybrid Search`). Default: `1,000`.
    pub knowledge_docs: usize,
    /// Number of top passages requested per Gate 7 hybrid query. Default: `8`.
    pub knowledge_top_k: usize,
    /// Message count for Gate 10 (`Shareable HTML Export`). Default: `1,000`.
    #[serde(default = "default_html_export_messages")]
    pub html_export_messages: usize,
    /// Fewest wheel frames for Gate 8a (`10k Scroll Frame Pacing`). Default: `300`.
    #[serde(default = "default_ui_scroll_steps")]
    pub ui_scroll_steps: usize,
    /// Fewest rows that Gate 8a scrolls through; it adds frames until it has. Default: `2,000`.
    #[serde(default = "default_ui_scroll_rows")]
    pub ui_scroll_rows: usize,
    /// Stream deltas into a new reply for Gate 8b; long replies get half. Default: `200`.
    #[serde(default = "default_ui_samples")]
    pub ui_token_samples: usize,
    /// Key events per draft length for Gate 8c. Default: `200`.
    #[serde(default = "default_ui_samples")]
    pub ui_keystroke_samples: usize,
    /// How often Gates 2 and 8a-8c repeat their work to keep the fastest time per sample. Default: `3`.
    #[serde(default = "default_latency_passes")]
    pub latency_passes: usize,
    /// Report Gates 8a-8c as skipped, for builds without optimization. Default: `false`.
    #[serde(default)]
    pub skip_ui_gates: bool,
    /// Enable Gate 9a/9b/9c real-binary cold start, idle RSS, and idle CPU checks.
    #[serde(default)]
    pub enable_app_gates: bool,
    /// Fail Gate 9a/9b/9c if the display server or release binary is unavailable.
    #[serde(default)]
    pub require_app_gates: bool,
    /// Number of isolated cold launches for Gate 9a/9b/9c. Default: `5`.
    #[serde(default = "default_app_runs")]
    pub app_runs: usize,
    /// Settle wait in ms before sampling idle RSS and idle CPU. Default: `5,000`.
    #[serde(default = "default_app_settle_ms")]
    pub app_settle_ms: u64,
    /// Idle CPU measurement window in ms after settle. Default: `2,000`.
    #[serde(default = "default_app_idle_cpu_ms")]
    pub app_idle_cpu_ms: u64,
    /// Maximum startup timeout in ms waiting for `SHALE_BENCH_READY_FILE`. Default: `15,000`.
    #[serde(default = "default_app_startup_timeout_ms")]
    pub app_startup_timeout_ms: u64,
    /// Directory for the per-launch Gate 9 app logs. Default: `None` (logs are not kept).
    #[serde(default)]
    pub app_log_dir: Option<PathBuf>,
    pub budgets: CiBudgets,
    pub desktop_budgets: DesktopBudgets,
}

const fn default_html_export_messages() -> usize {
    1_000
}

const fn default_ui_samples() -> usize {
    200
}

const fn default_ui_scroll_steps() -> usize {
    300
}

const fn default_ui_scroll_rows() -> usize {
    2_000
}

const fn default_latency_passes() -> usize {
    3
}

const fn default_app_runs() -> usize {
    5
}

const fn default_app_settle_ms() -> u64 {
    5_000
}

const fn default_app_idle_cpu_ms() -> u64 {
    2_000
}

const fn default_app_startup_timeout_ms() -> u64 {
    15_000
}

impl Default for CiRunConfig {
    fn default() -> Self {
        Self {
            seed: DEFAULT_SEED,
            tree_messages: 10_000,
            tree_switch_depth: 1_000,
            fts_messages: 100_000,
            fts_messages_per_chat: 50,
            working_set_chats: 50,
            working_set_messages_per_chat: 500,
            arena_tps: 80.0,
            arena_ttft_ms: 40,
            arena_tokens_per_column: 200,
            binary_path: None,
            bench_binary_path: None,
            require_binary: false,
            knowledge_docs: DEFAULT_KNOWLEDGE_DOC_COUNT,
            knowledge_top_k: DEFAULT_KNOWLEDGE_TOP_K,
            html_export_messages: default_html_export_messages(),
            ui_scroll_steps: default_ui_scroll_steps(),
            ui_scroll_rows: default_ui_scroll_rows(),
            ui_token_samples: default_ui_samples(),
            ui_keystroke_samples: default_ui_samples(),
            latency_passes: default_latency_passes(),
            skip_ui_gates: false,
            enable_app_gates: false,
            require_app_gates: false,
            app_runs: default_app_runs(),
            app_settle_ms: default_app_settle_ms(),
            app_idle_cpu_ms: default_app_idle_cpu_ms(),
            app_startup_timeout_ms: default_app_startup_timeout_ms(),
            app_log_dir: None,
            budgets: CiBudgets::default(),
            desktop_budgets: DesktopBudgets::default(),
        }
    }
}

impl CiRunConfig {
    /// Applies a single `--messages <N>` scale override (used for quick smoke passes such as
    /// `shale-bench ci --messages 10000`).
    #[must_use]
    pub fn with_message_scale(mut self, messages: usize) -> Self {
        let clamped = messages.max(100);
        self.fts_messages = clamped;
        self.tree_messages = clamped.min(10_000);
        if clamped < 10_000 {
            self.tree_switch_depth = (clamped / 4).clamp(10, 1_000);
            let scaled_chats = (clamped / 100).clamp(4, 50);
            self.working_set_chats = scaled_chats;
            self.working_set_messages_per_chat = (clamped / scaled_chats).max(20);
            self.knowledge_docs = (clamped / 5).clamp(50, DEFAULT_KNOWLEDGE_DOC_COUNT);
            self.html_export_messages = (clamped / 10).max(40);
            self.ui_scroll_steps = 15;
            self.ui_scroll_rows = 0;
            // A delta into a long reply takes hundreds of milliseconds without optimization.
            self.ui_token_samples = 5;
            self.ui_keystroke_samples = 15;
            self.latency_passes = 1;
        }
        self
    }
}

/// Output captured by [`run_working_set_probe`] (typically inside a clean isolated child process).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingSetProbeResult {
    pub rss_before_kb: u64,
    pub rss_after_kb: u64,
    pub pss_after_kb: Option<u64>,
    pub loaded_chats: usize,
    pub loaded_messages: usize,
}

/// Complete report returned by [`run_ci_suite`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CiSuiteReport {
    pub hardware: HardwareInfo,
    pub seed: u64,
    pub gates: Vec<GateMeasurement>,
    /// Latency per bucket of the gates that measure several kinds of work.
    #[serde(default)]
    pub latency_buckets: Vec<LatencyBucket>,
    pub arena_detail: ArenaThroughputReport,
    pub knowledge_detail: KnowledgeBenchDetail,
    pub budgets: CiBudgets,
    pub desktop_budgets: DesktopBudgets,
}

impl CiSuiteReport {
    /// Returns `true` if any evaluated gate has status [`GateStatus::Fail`].
    #[must_use]
    pub fn has_failures(&self) -> bool {
        self.gates.iter().any(|g| g.status.is_failure())
    }
}

/// Fails unless a panicking blocking task surfaces as a `JoinError`.
///
/// `cargo test` always unwinds, so this runs in the benchmark binary instead: CI
/// builds it with the same release profile as the desktop app. With
/// `panic = "abort"` this ends the whole process.
async fn ensure_task_panics_are_recoverable() -> Result<()> {
    // `resume_unwind` skips the panic hook, which keeps CI logs free of a scary message.
    let outcome = tokio::task::spawn_blocking(|| {
        std::panic::resume_unwind(Box::new("panic recovery probe"));
    })
    .await;
    anyhow::ensure!(
        outcome.is_err_and(|err| err.is_panic()),
        "a panicking task was not reported as a recoverable JoinError"
    );
    Ok(())
}

/// Executes all deterministic CI performance gates and returns a [`CiSuiteReport`].
pub async fn run_ci_suite(config: &CiRunConfig) -> Result<CiSuiteReport> {
    ensure_task_panics_are_recoverable().await?;
    let hardware = HardwareInfo::detect();
    let mut gates = Vec::with_capacity(14);

    // Gate 1a & 1b: ConversationTree 10k reconstruction & depth-1000 sibling branch switch.
    let (gate_load, gate_switch) = bench_conversation_tree(config)?;
    gates.push(gate_load);
    gates.push(gate_switch);

    // Gate 2: SQLite WAL + FTS5 full-text search via `shale_store::Store::search_messages`.
    let (gate_fts, mut latency_buckets) = bench_sqlite_fts5(config)?;
    gates.push(gate_fts);

    // Gate 3: Loaded working-set RSS in an isolated process loading from `shale_store::Store`.
    let gate_rss = bench_working_set_rss(config)?;
    gates.push(gate_rss);

    // Gate 4: 4-way parallel Arena SSE streaming throughput via `shale-providers` + `shale-core::markdown`.
    let (gate_arena, arena_detail) = bench_arena_parallel_sse(config).await?;
    gates.push(gate_arena);

    // Gate 5: Stripped release binary size (< 30 MB gzip-9 / < 60 MB raw) with headroom tracking.
    let gate_binary = bench_release_binary_size(config);
    gates.push(gate_binary);

    // Gate 7: Local knowledge base 1,000-document indexing & hybrid BM25+vector search.
    let (gate_knowledge, knowledge_detail) = run_knowledge_gate(&KnowledgeBenchConfig {
        seed: config.seed,
        doc_count: config.knowledge_docs,
        top_k: config.knowledge_top_k,
        budget_p50_ms: config.budgets.knowledge_1k_p50_ms,
        budget_p95_ms: config.budgets.knowledge_1k_p95_ms,
    })?;
    gates.push(gate_knowledge);

    // Gates 8a, 8b, 8c: Headless GPUI 10k scroll, stream delta to paint, key input to paint.
    let ui_report = bench_headless_ui_gates(config)?;
    gates.extend(ui_report.gates);
    latency_buckets.extend(ui_report.buckets);

    // Gates 9a, 9b, 9c: Real-binary cold start, idle RSS, and background idle CPU (when enabled).
    let app_gates = bench_app_runtime_gates(config, &hardware)?;
    gates.extend(app_gates);

    // Gate 10: Shareable HTML export of 1,000 messages, and how its time grows with the length.
    gates.push(bench_html_export(config));

    Ok(CiSuiteReport {
        hardware,
        seed: config.seed,
        gates,
        latency_buckets,
        arena_detail,
        knowledge_detail,
        budgets: config.budgets,
        desktop_budgets: config.desktop_budgets,
    })
}

/// Loads every conversation summary and full [`ConversationTree`] from `db_path` via
/// [`shale_store::Store`] and records before/after resident memory in KiB.
///
/// Invoked inside a fresh child process (`shale-bench working-set-probe --db <path>`) by
/// Gate 3 so allocator/mmap pages from earlier benchmark gates never contaminate the delta.
pub fn run_working_set_probe(db_path: &Path) -> Result<WorkingSetProbeResult> {
    let rss_before_kb = read_self_rss_kb().unwrap_or(0);
    let store = open_shale_store(db_path)?;

    let summaries = store
        .list_conversations()
        .context("working-set probe failed to list conversations from shale-store")?;
    let mut loaded_trees = Vec::with_capacity(summaries.len());
    for summary in &summaries {
        let tree = store.load_tree(summary.id).with_context(|| {
            format!(
                "working-set probe failed to load ConversationTree {} from shale-store",
                summary.id
            )
        })?;
        loaded_trees.push(tree);
    }

    let loaded_chats = loaded_trees.len();
    let loaded_messages: usize = loaded_trees.iter().map(ConversationTree::len).sum();
    let rss_after_kb = read_self_rss_kb().unwrap_or(0);
    let pss_after_kb = read_self_pss_kb();

    std::hint::black_box(&loaded_trees);
    std::hint::black_box(&summaries);
    std::hint::black_box(&store);

    Ok(WorkingSetProbeResult {
        rss_before_kb,
        rss_after_kb,
        pss_after_kb,
        loaded_chats,
        loaded_messages,
    })
}

pub(crate) fn bench_conversation_tree(
    config: &CiRunConfig,
) -> Result<(GateMeasurement, GateMeasurement)> {
    let fixture = generate_single_branching_tree(
        config.seed,
        config.tree_messages,
        config.tree_switch_depth,
    )?;

    let warmup_runs = 2usize;
    let measured_runs = if cfg!(debug_assertions) {
        7usize
    } else {
        15usize
    };

    for _ in 0..warmup_runs {
        let conv = fixture.conversation.clone();
        let msgs = fixture.messages.clone();
        let tree = ConversationTree::from_messages(conv, msgs)
            .context("warmup ConversationTree::from_messages failed")?;
        std::hint::black_box(tree.len());
    }

    let mut load_samples_ms = Vec::with_capacity(measured_runs);
    let mut retained_tree: Option<ConversationTree> = None;

    for _ in 0..measured_runs {
        let conv = fixture.conversation.clone();
        let msgs = fixture.messages.clone();
        let t0 = Instant::now();
        let tree = ConversationTree::from_messages(conv, msgs)
            .context("measured ConversationTree::from_messages failed")?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        std::hint::black_box(tree.len());
        load_samples_ms.push(elapsed_ms);
        retained_tree = Some(tree);
    }

    let load_stats = SummaryStats::from_samples(&load_samples_ms);
    let load_status =
        GateMeasurement::evaluate_upper_bound(load_stats.p50, config.budgets.tree_load_10k_p50_ms);
    let target_note = if load_stats.p50 <= config.budgets.tree_load_10k_target_ms {
        format!(
            "meets < {:.0} ms O(N) target ({} nodes, max trunk depth >= {})",
            config.budgets.tree_load_10k_target_ms,
            fixture.messages.len(),
            fixture.pivot_depth
        )
    } else {
        format!(
            "{} nodes (profile={}, target < {:.0} ms in release with O(N) cycle check)",
            fixture.messages.len(),
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
            config.budgets.tree_load_10k_target_ms
        )
    };

    let gate_load = GateMeasurement {
        gate_id: "gate1a_tree_load".to_owned(),
        title: "ConversationTree Load".to_owned(),
        workload: format!(
            "{} branching messages (`from_messages`)",
            fixture.messages.len()
        ),
        unit: "ms".to_owned(),
        budget_label: format!("p50 < {:.1} ms", config.budgets.tree_load_10k_p50_ms),
        budget_limit: config.budgets.tree_load_10k_p50_ms,
        stats: Some(load_stats),
        status: load_status,
        notes: target_note,
    };

    // Gate 1b: Measure `switch_sibling` alternating +1 / -1 at `fixture.pivot_depth`.
    let mut tree = match retained_tree {
        Some(t) => t,
        None => ConversationTree::from_messages(fixture.conversation, fixture.messages)?,
    };

    let verified_depth = tree
        .active_path(fixture.pivot_primary_id)
        .len()
        .saturating_sub(1);

    for i in 0..10usize {
        if i % 2 == 0 {
            let _ = tree.switch_sibling(fixture.pivot_primary_id, 1)?;
        } else {
            let _ = tree.switch_sibling(fixture.pivot_alt_sibling_id, -1)?;
        }
    }

    let switch_iters = 100usize;
    let mut switch_samples_ms = Vec::with_capacity(switch_iters);
    for i in 0..switch_iters {
        let t0 = Instant::now();
        let leaf = if i % 2 == 0 {
            tree.switch_sibling(fixture.pivot_primary_id, 1)?
        } else {
            tree.switch_sibling(fixture.pivot_alt_sibling_id, -1)?
        };
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        std::hint::black_box(leaf);
        switch_samples_ms.push(elapsed_ms);
    }

    let switch_stats = SummaryStats::from_samples(&switch_samples_ms);
    let switch_status = GateMeasurement::evaluate_upper_bound(
        switch_stats.p50,
        config.budgets.tree_switch_d1000_p50_ms,
    );

    let gate_switch = GateMeasurement {
        gate_id: "gate1b_tree_switch".to_owned(),
        title: "ConversationTree Branch Switch".to_owned(),
        workload: format!("`switch_sibling` at depth {verified_depth} ({switch_iters} switches)"),
        unit: "ms".to_owned(),
        budget_label: format!("p50 < {:.1} ms", config.budgets.tree_switch_d1000_p50_ms),
        budget_limit: config.budgets.tree_switch_d1000_p50_ms,
        stats: Some(switch_stats),
        status: switch_status,
        notes: format!(
            "O(depth) ancestor update + preferred leaf descent ({:.1} µs median)",
            switch_stats.p50 * 1_000.0
        ),
    };

    Ok((gate_load, gate_switch))
}

/// Corpora below this size have too few messages for the expected hits of each query bucket.
const MIN_MESSAGES_FOR_EXPECTED_HITS: usize = 10_000;

pub(crate) fn bench_sqlite_fts5(
    config: &CiRunConfig,
) -> Result<(GateMeasurement, Vec<LatencyBucket>)> {
    const GATE_ID: &str = "gate2_sqlite_fts5";
    const SEARCH_LIMIT: usize = 50;
    let temp_dir = TempDir::new().context("failed to create temp directory for FTS5 benchmark")?;
    let db_path = temp_dir.path().join("shale_fts5_bench.sqlite");

    let seed_cfg = SeedConfig::custom(
        config.seed,
        config.fts_messages,
        config.fts_messages_per_chat,
    );

    let seed_start = Instant::now();
    let (conv_count, msg_count) = seed_sqlite_database(seed_cfg, &db_path)?;
    let seed_secs = seed_start.elapsed().as_secs_f64();

    let query_buckets = fts5_query_buckets(conv_count, SEARCH_LIMIT);
    let query_count: usize = query_buckets.iter().map(|b| b.queries.len()).sum();
    let mut total_hits = 0usize;
    let mut unexpected_hits = Vec::new();
    let mut passes = Vec::with_capacity(config.latency_passes.max(1));
    for pass in 0..config.latency_passes.max(1) {
        // A new store has an empty page cache, so every pass does the same work.
        let store = open_shale_store(&db_path)?;
        // Not one of the measured queries, whose pages would then be cached already.
        store
            .search_messages("warmup", SEARCH_LIMIT)
            .context("warmup Store::search_messages failed")?;

        let mut samples_ms = Vec::with_capacity(query_count);
        for bucket in &query_buckets {
            for query in &bucket.queries {
                let started_at = Instant::now();
                let (hits, _) = store
                    .search_messages(query, SEARCH_LIMIT)
                    .with_context(|| format!("Store::search_messages failed for '{query}'"))?;
                samples_ms.push(started_at.elapsed().as_secs_f64() * 1_000.0);
                if pass == 0 {
                    total_hits += hits.len();
                    let (fewest, most) = bucket.expected_hits;
                    if msg_count >= MIN_MESSAGES_FOR_EXPECTED_HITS
                        && !(fewest..=most).contains(&hits.len())
                    {
                        unexpected_hits.push(format!(
                            "'{query}' ({}) returned {} hits, expected {fewest} to {most}",
                            bucket.name,
                            hits.len()
                        ));
                    }
                }
                std::hint::black_box(hits);
            }
        }
        passes.push(samples_ms);
    }
    let samples_ms =
        fastest_per_sample(&passes).context("FTS5 passes recorded different sample counts")?;

    let mut remaining = samples_ms.as_slice();
    let mut buckets = Vec::with_capacity(query_buckets.len());
    for bucket in &query_buckets {
        let (bucket_samples, rest) = remaining.split_at(bucket.queries.len());
        remaining = rest;
        buckets.push(LatencyBucket::new(
            GATE_ID,
            bucket.name,
            bucket_samples,
            config.budgets.fts5_100k_p50_ms,
            Some(config.budgets.fts5_100k_p95_ms),
        ));
    }
    let worst = worst_bucket(&buckets).context("Gate 2 needs a query bucket")?;

    let db_bytes = fs::metadata(&db_path).map_or(0, |m| m.len())
        + fs::metadata(temp_dir.path().join("shale_fts5_bench.sqlite-wal")).map_or(0, |m| m.len());
    let db_mib = (db_bytes as f64) / (1_024.0 * 1_024.0);

    let failed = !unexpected_hits.is_empty() || buckets.iter().any(LatencyBucket::fails_gate);
    let mut notes = format!(
        "slowest bucket: {}; {total_hits} ranked hits across {query_count} `shale-store` queries (fastest of {} passes per query); DB size {db_mib:.1} MiB (seeded in {seed_secs:.2}s, WAL + porter unicode61)",
        worst.name,
        config.latency_passes.max(1)
    );
    if !unexpected_hits.is_empty() {
        let _ = write!(notes, "; WRONG WORKLOAD: {}", unexpected_hits.join("; "));
    }

    let gate = GateMeasurement {
        gate_id: GATE_ID.to_owned(),
        title: "SQLite FTS5 Search".to_owned(),
        workload: format!(
            "{msg_count} messages ({conv_count} chats × {}), {query_count} `Store::search_messages` queries in {} buckets (`LIMIT {SEARCH_LIMIT}`)",
            config.fts_messages_per_chat,
            buckets.len()
        ),
        unit: "ms".to_owned(),
        budget_label: format!(
            "p50 < {:.1} ms & p95 < {:.1} ms",
            config.budgets.fts5_100k_p50_ms, config.budgets.fts5_100k_p95_ms
        ),
        budget_limit: config.budgets.fts5_100k_p95_ms,
        stats: Some(worst.stats),
        status: if failed {
            GateStatus::Fail
        } else {
            GateStatus::Pass
        },
        notes,
    };
    Ok((gate, buckets))
}

fn bench_working_set_rss(config: &CiRunConfig) -> Result<GateMeasurement> {
    let total_ws_messages = config.working_set_chats * config.working_set_messages_per_chat;

    let temp_dir =
        TempDir::new().context("failed to create temp directory for working-set SQLite DB")?;
    let db_path = temp_dir.path().join("shale_working_set.sqlite");
    let ws_cfg = SeedConfig::custom(
        config.seed ^ 0xABCD_0025,
        total_ws_messages,
        config.working_set_messages_per_chat,
    );

    // Seed the database and close all parent handles before probing in an isolated child process.
    let _ = seed_sqlite_database(ws_cfg, &db_path)?;

    let (probe, isolation_label) = match resolve_bench_binary(config.bench_binary_path.as_deref()) {
        Some(probe_bin) => (
            spawn_isolated_working_set_probe(&probe_bin, &db_path)?,
            "isolated child process",
        ),
        None => (
            run_working_set_probe(&db_path)?,
            "in-process fallback (probe binary unavailable)",
        ),
    };

    let rss_after_mib = (probe.rss_after_kb as f64) / 1_024.0;
    let delta_mib = (probe.rss_after_kb.saturating_sub(probe.rss_before_kb) as f64) / 1_024.0;
    let pss_note = probe.pss_after_kb.map_or_else(
        || "PSS n/a on platform".to_owned(),
        |pss_kb| format!("PSS {:.1} MiB", (pss_kb as f64) / 1_024.0),
    );

    let status = if probe.rss_after_kb > 0
        && probe.loaded_messages == total_ws_messages
        && probe.loaded_chats == config.working_set_chats
    {
        GateMeasurement::evaluate_upper_bound(rss_after_mib, config.budgets.working_set_rss_max_mib)
    } else {
        GateStatus::Fail
    };

    Ok(GateMeasurement {
        gate_id: "gate3_working_set_rss".to_owned(),
        title: "Store Working-Set RSS (Headless)".to_owned(),
        workload: format!(
            "{} chats × {} messages = {} loaded `shale-store` trees + summaries + WAL handle (headless `Store::load_tree` probe; excludes GPUI, fonts, layout, GPU buffers)",
            probe.loaded_chats, config.working_set_messages_per_chat, probe.loaded_messages
        ),
        unit: "MiB".to_owned(),
        budget_label: format!("< {:.0} MiB", config.budgets.working_set_rss_max_mib),
        budget_limit: config.budgets.working_set_rss_max_mib,
        stats: Some(SummaryStats::single(rss_after_mib)),
        status,
        notes: format!(
            "VmRSS {rss_after_mib:.1} MiB ({pss_note}; working-set delta +{delta_mib:.1} MiB; {isolation_label}; library-only, not full GUI app RAM)"
        ),
    })
}

/// Resolves the `shale-bench` executable used to spawn Gate 3's isolated
/// `working-set-probe` child process.
///
/// Resolution order:
/// 1. Explicit path (`CiRunConfig::bench_binary_path`).
/// 2. `SHALE_BENCH_BIN` environment variable.
/// 3. `std::env::current_exe()` when it is `shale-bench` (or accepts `working-set-probe`).
/// 4. Sibling/ancestor `shale-bench(.exe)` relative to `current_exe()`.
/// 5. `CARGO_TARGET_DIR/{debug,release}` and `target/{debug,release}`.
#[must_use]
pub fn resolve_bench_binary(explicit: Option<&Path>) -> Option<PathBuf> {
    let env_bin = std::env::var_os("SHALE_BENCH_BIN").map(PathBuf::from);
    let current_exe = std::env::current_exe().ok();
    let cargo_target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);

    resolve_bench_binary_with(
        explicit,
        env_bin.as_deref(),
        current_exe.as_deref(),
        cargo_target_dir.as_deref(),
        std::env::consts::EXE_SUFFIX,
        exe_accepts_working_set_probe,
    )
}

fn exe_accepts_working_set_probe(exe: &Path) -> bool {
    let Some(stem) = exe.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    if stem.eq_ignore_ascii_case("shale-bench") {
        return true;
    }
    if !stem.to_ascii_lowercase().starts_with("shale-bench") {
        return false;
    }
    Command::new(exe)
        .args(["working-set-probe", "--help"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()
        .is_some_and(|out| {
            out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("working-set-probe")
        })
}

fn resolve_bench_binary_with<F>(
    explicit: Option<&Path>,
    env_bin: Option<&Path>,
    current_exe: Option<&Path>,
    cargo_target_dir: Option<&Path>,
    exe_suffix: &str,
    accepts_probe: F,
) -> Option<PathBuf>
where
    F: Fn(&Path) -> bool,
{
    if let Some(path) = explicit
        && path.is_file()
    {
        return Some(path.to_path_buf());
    }

    if let Some(path) = env_bin
        && !path.as_os_str().is_empty()
        && path.is_file()
    {
        return Some(path.to_path_buf());
    }

    let bin_name = format!("shale-bench{exe_suffix}");
    if let Some(exe) = current_exe {
        if exe.is_file() && accepts_probe(exe) {
            return Some(exe.to_path_buf());
        }
        // Walk up ancestors of `current_exe` (up to 6 levels) so both legacy
        // `target/<profile>/deps/<test>` and Cargo build-dir
        // `target/<profile>/build/<pkg>/<hash>/out/<test>` layouts find
        // `target/<profile>/shale-bench(.exe)`.
        let mut cursor = exe.parent();
        for _ in 0..6 {
            let Some(dir) = cursor else {
                break;
            };
            let candidate = dir.join(&bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
            cursor = dir.parent();
        }
    }

    let profiles: [&str; 2] = if cfg!(debug_assertions) {
        ["debug", "release"]
    } else {
        ["release", "debug"]
    };

    if let Some(target_dir) = cargo_target_dir {
        for profile in profiles {
            let candidate = target_dir.join(profile).join(&bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    for profile in profiles {
        let candidate = PathBuf::from("target").join(profile).join(&bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

fn spawn_isolated_working_set_probe(
    probe_bin: &Path,
    db_path: &Path,
) -> Result<WorkingSetProbeResult> {
    let output = Command::new(probe_bin)
        .arg("working-set-probe")
        .arg("--db")
        .arg(db_path)
        .stdin(Stdio::null())
        .output()
        .with_context(|| {
            format!(
                "failed spawning isolated working-set probe '{}'",
                probe_bin.display()
            )
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "isolated working-set probe exited with {}: {}",
            output.status,
            stderr.trim()
        );
    }

    let stdout = String::from_utf8(output.stdout)
        .context("isolated working-set probe emitted non-UTF-8 stdout")?;
    serde_json::from_str::<WorkingSetProbeResult>(stdout.trim()).with_context(|| {
        format!(
            "failed to parse working-set probe JSON output: {}",
            stdout.trim()
        )
    })
}

async fn bench_arena_parallel_sse(
    config: &CiRunConfig,
) -> Result<(GateMeasurement, ArenaThroughputReport)> {
    let mock_cfg = MockServerConfig {
        bind_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        tokens_per_sec: config.arena_tps,
        ttft_ms: config.arena_ttft_ms,
        tokens_per_response: config.arena_tokens_per_column,
        seed: config.seed,
        ..MockServerConfig::default()
    };

    let server = spawn_mock_server(mock_cfg).await?;
    let base_url = server.base_url_v1();
    let models: Vec<&str> = MOCK_ARENA_MODELS.iter().map(|&(id, ..)| id).collect();

    let report = consume_arena_streams(
        &base_url,
        &models,
        config.arena_tokens_per_column,
        Duration::from_millis(8),
        config.seed,
    )
    .await?;

    server.shutdown().await;

    let all_usage_accurate = report.columns.iter().all(|c| {
        c.usage
            .is_some_and(|u| u.output_tokens == config.arena_tokens_per_column as u64)
    });
    // Each 8 ms coalescing window can emit at most `total_ms / 8 + 15` flushes per column.
    let coalescing_bounded = report.columns.iter().all(|c| {
        let max_expected = ((c.latency.total_ms / 8) as usize).saturating_add(15);
        c.coalesced_flushes > 0 && c.coalesced_flushes <= max_expected
    });
    // Genuine 8 ms coalescing must merge multi-token bursts so flushes < raw token chunks.
    let coalescing_effective = report
        .columns
        .iter()
        .all(|c| c.token_chunks_received <= 1 || c.coalesced_flushes < c.token_chunks_received);
    let markdown_exercised = report.columns.iter().all(|c| c.markdown_blocks_parsed > 0);

    let flush_p95 = report.flush_cpu_stats_ms.p95;
    let status = if report.dropped_tokens == 0
        && report.exact_content_match
        && all_usage_accurate
        && coalescing_bounded
        && coalescing_effective
        && markdown_exercised
        && flush_p95 <= config.budgets.arena_flush_cpu_p95_ms
    {
        GateStatus::Pass
    } else {
        GateStatus::Fail
    };

    let avg_ttft = report
        .columns
        .iter()
        .map(|c| c.latency.ttft_ms as f64)
        .sum::<f64>()
        / (report.columns.len() as f64);
    let reduction_pct = if report.total_tokens_received > 0 {
        (1.0 - (report.total_flushes as f64) / (report.total_tokens_received as f64)) * 100.0
    } else {
        0.0
    };

    let gate = GateMeasurement {
        gate_id: "gate4_arena_4way_sse".to_owned(),
        title: "4-Way Arena Flush CPU, Tokens Dropped (Headless)".to_owned(),
        workload: format!(
            "4 concurrent `shale-providers` streams × {:.0} tok/s ({} tokens, 8 ms coalescer + Markdown string append/block split; no GPUI layout/paint)",
            config.arena_tps, report.expected_total_tokens
        ),
        unit: "ms".to_owned(),
        budget_label: format!(
            "p95 < {:.1} ms/flush & 0 dropped tokens",
            config.budgets.arena_flush_cpu_p95_ms
        ),
        budget_limit: config.budgets.arena_flush_cpu_p95_ms,
        stats: Some(report.flush_cpu_stats_ms),
        status,
        notes: format!(
            "{}/{} tokens verified ({} dropped tokens; does not measure token-to-pixel or dropped frames), {:.1} agg tok/s, avg TTFT {:.1} ms, {} coalesced flushes ({reduction_pct:.0}% reduction), {} Markdown blocks parsed",
            report.total_tokens_received,
            report.expected_total_tokens,
            report.dropped_tokens,
            report.aggregate_tokens_per_sec,
            avg_ttft,
            report.total_flushes,
            report.total_markdown_blocks_parsed,
        ),
    };

    Ok((gate, report))
}

struct ByteCounter(u64);

impl IoWrite for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len() as u64);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn measure_gzip_best_bytes(path: &Path) -> io::Result<u64> {
    let file = fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut encoder = GzEncoder::new(ByteCounter(0), Compression::best());
    io::copy(&mut reader, &mut encoder)?;
    let counter = encoder.finish()?;
    Ok(counter.0)
}

fn bench_release_binary_size(config: &CiRunConfig) -> GateMeasurement {
    let resolved = resolve_release_binary_path(config.binary_path.as_deref());
    let limit_mb = (config.budgets.release_binary_max_bytes as f64) / 1_000_000.0;
    let raw_limit_mb = (config.budgets.release_binary_raw_max_bytes as f64) / 1_000_000.0;
    let budget_label = format!("< {limit_mb:.1} MB gzip-9 (< {raw_limit_mb:.0} MB raw)");

    if let Some(path) = resolved
        && let Ok(meta) = fs::metadata(&path)
        && let Ok(compressed_bytes) = measure_gzip_best_bytes(&path)
    {
        let raw_bytes = meta.len();
        let compressed_mb = (compressed_bytes as f64) / 1_000_000.0;
        let compressed_mib = (compressed_bytes as f64) / (1_024.0 * 1_024.0);
        let raw_mb = (raw_bytes as f64) / 1_000_000.0;
        let raw_mib = (raw_bytes as f64) / (1_024.0 * 1_024.0);
        let compressed_headroom_mb = limit_mb - compressed_mb;
        let compressed_headroom_pct = if limit_mb > 0.0 {
            (compressed_headroom_mb / limit_mb) * 100.0
        } else {
            0.0
        };
        let raw_headroom_mb = raw_limit_mb - raw_mb;
        let raw_headroom_pct = if raw_limit_mb > 0.0 {
            (raw_headroom_mb / raw_limit_mb) * 100.0
        } else {
            0.0
        };
        let status = if compressed_bytes < config.budgets.release_binary_max_bytes
            && raw_bytes < config.budgets.release_binary_raw_max_bytes
        {
            GateStatus::Pass
        } else {
            GateStatus::Fail
        };
        return GateMeasurement {
            gate_id: "gate5_release_binary_size".to_owned(),
            title: "Release Download Size (gzip-9)".to_owned(),
            workload: format!("`{}`", path.display()),
            unit: "MB".to_owned(),
            budget_label,
            budget_limit: limit_mb,
            stats: Some(SummaryStats::single(compressed_mb)),
            status,
            notes: format!(
                "{compressed_bytes} B compressed ({compressed_mb:.2} MB / {compressed_mib:.2} MiB, headroom {compressed_headroom_mb:+.2} MB / {compressed_headroom_pct:.1}%); {raw_bytes} B raw ({raw_mb:.2} MB / {raw_mib:.2} MiB, headroom {raw_headroom_mb:+.2} MB / {raw_headroom_pct:.1}%)"
            ),
        };
    }

    let status = if config.require_binary {
        GateStatus::Fail
    } else {
        GateStatus::Skipped
    };

    GateMeasurement {
        gate_id: "gate5_release_binary_size".to_owned(),
        title: "Release Download Size (gzip-9)".to_owned(),
        workload: format!("`target/release/shale{}`", std::env::consts::EXE_SUFFIX),
        unit: "MB".to_owned(),
        budget_label,
        budget_limit: limit_mb,
        stats: None,
        status,
        notes: "release binary not present yet; build `cargo build --release -p shale-app` or pass `--binary <path>`".to_owned(),
    }
}

/// Builds candidate release binary paths for `shale` / `shale-app` with platform `exe_suffix`.
#[must_use]
pub fn release_binary_candidates(cargo_target_dir: Option<&str>, exe_suffix: &str) -> Vec<PathBuf> {
    let shale_bin = format!("shale{exe_suffix}");
    let shale_app_bin = format!("shale-app{exe_suffix}");
    let mut candidates = Vec::new();
    if let Some(target_dir) = cargo_target_dir {
        let base = PathBuf::from(target_dir);
        candidates.push(base.join("release").join(&shale_bin));
        candidates.push(base.join("release").join(&shale_app_bin));
    }
    candidates.push(PathBuf::from("target").join("release").join(&shale_bin));
    candidates.push(PathBuf::from("target").join("release").join(&shale_app_bin));
    candidates
}

pub(crate) fn resolve_release_binary_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }

    let target_dir = std::env::var("CARGO_TARGET_DIR").ok();
    release_binary_candidates(target_dir.as_deref(), std::env::consts::EXE_SUFFIX)
        .into_iter()
        .find(|p| p.is_file())
}

// ============================================================================
// Publication-Grade Markdown (`BENCHMARKS.md`) & CSV Formatters
// ============================================================================

/// Keeps multi-line gate notes (such as app output) inside one Markdown table cell.
fn markdown_table_cell(text: &str) -> String {
    text.replace('|', "\\|")
        .replace("\r\n", "<br>")
        .replace(['\r', '\n'], "<br>")
}

const GATE_COLD_START_ID: &str = "gate9a_cold_start_first_frame";
const GATE_IDLE_RSS_ID: &str = "gate9b_idle_rss";
const GATE_IDLE_CPU_ID: &str = "gate9c_idle_cpu";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppGateOutcome {
    /// Gate was absent or skipped.
    Skipped,
    /// Gate failed before producing any measured samples (`stats.is_none()`).
    FailedUnmeasured,
    /// Gate recorded partial samples and failed due to missed readiness or early exit.
    FailedIncomplete,
    /// Gate completed all runs and passed or failed its budget (`stats.is_some()`).
    Measured(GateStatus),
}

fn find_gate<'a>(report: &'a CiSuiteReport, gate_id: &str) -> Option<&'a GateMeasurement> {
    report.gates.iter().find(|g| g.gate_id == gate_id)
}

fn is_incomplete_app_gate_notes(notes: &str) -> bool {
    let lower = notes.to_ascii_lowercase();
    lower.contains("incomplete") || lower.contains("missed shale_bench_ready_file")
}

fn classify_app_gate(gate: Option<&GateMeasurement>) -> AppGateOutcome {
    let Some(g) = gate else {
        return AppGateOutcome::Skipped;
    };
    match (g.status, g.stats) {
        (GateStatus::Skipped, _) | (GateStatus::Pass, None) => AppGateOutcome::Skipped,
        (GateStatus::Fail, None) => AppGateOutcome::FailedUnmeasured,
        (GateStatus::Fail, Some(_)) if is_incomplete_app_gate_notes(&g.notes) => {
            AppGateOutcome::FailedIncomplete
        }
        (status, Some(_)) => AppGateOutcome::Measured(status),
    }
}

/// Purely determines whether the report's app runtime gates ran under a software rasterizer
/// (such as Xvfb/Lavapipe) rather than native GPU hardware, without reading host env vars.
fn report_uses_software_rasterizer(
    report: &CiSuiteReport,
    app_gates: &[Option<&GateMeasurement>],
) -> bool {
    for gate in app_gates.iter().flatten() {
        let lower = gate.notes.to_ascii_lowercase();
        if lower.contains("xvfb/lavapipe") || lower.contains("software vulkan") {
            return true;
        }
        if lower.contains("native hardware gpu") {
            return false;
        }
    }
    let lower = report.hardware.gpu_and_display.to_ascii_lowercase();
    lower.contains("lavapipe")
        || lower.contains("llvmpipe")
        || lower.contains("software vulkan")
        || lower.contains("swiftshader")
}

/// Extracts a measured `PSS p50 ... MiB` fragment from `gate9b_idle_rss.notes`, returning `None`
/// when PSS is unavailable (`PSS n/a`) or unmeasured.
fn extract_pss_summary(notes: &str) -> Option<&str> {
    let start = notes.find("PSS p50 ")?;
    let rest = &notes[start..];
    let end = rest.find([';', ')']).unwrap_or(rest.len());
    Some(rest[..end].trim())
}

/// Explains why `gate9b_idle_rss` carries no PSS figure. Only an explicit `PSS n/a` note means the
/// host lacks PSS: incomplete runs omit PSS from their notes even when some samples had it.
fn missing_pss_reason(gate: Option<&GateMeasurement>) -> &'static str {
    match gate {
        None => "idle RSS gate did not run",
        Some(g) if g.status == GateStatus::Skipped => "idle RSS gate did not run",
        Some(g) if g.notes.contains("PSS n/a") => "unavailable on host",
        Some(_) => "not reported because idle RSS sampling was incomplete",
    }
}

/// Returns the measured PSS fragment, or an explicit unmeasured status with its reason.
fn format_pss_status(gate: &GateMeasurement) -> String {
    extract_pss_summary(&gate.notes).map_or_else(
        || format!("PSS not yet measured ({})", missing_pss_reason(Some(gate))),
        str::to_owned,
    )
}

fn sanitize_md_table_cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn format_gate_stat_pair(stats: SummaryStats, unit: &str) -> String {
    let sep = if unit == "%" { "" } else { " " };
    if stats.count == 1 {
        format!("p50 {:.2}{sep}{unit} (n=1)", stats.p50)
    } else {
        format!(
            "p50 {:.2}{sep}{unit}, p95 {:.2}{sep}{unit} (n={})",
            stats.p50, stats.p95, stats.count
        )
    }
}

fn format_app_gate_scope_entry(
    label: &str,
    gate: &GateMeasurement,
    outcome: AppGateOutcome,
) -> Option<String> {
    match outcome {
        AppGateOutcome::Skipped => None,
        AppGateOutcome::FailedUnmeasured => Some(format!(
            "{label} (`{}`: **FAIL**, unmeasured)",
            gate.gate_id
        )),
        AppGateOutcome::FailedIncomplete => {
            let stats = gate.stats?;
            let summary = format_gate_stat_pair(stats, &gate.unit);
            let pss = if gate.gate_id == GATE_IDLE_RSS_ID {
                format!(", {}", format_pss_status(gate))
            } else {
                String::new()
            };
            Some(format!(
                "{label} (`{}`: **FAIL** incomplete, {summary}{pss})",
                gate.gate_id
            ))
        }
        AppGateOutcome::Measured(status) => {
            let stats = gate.stats?;
            let summary = format_gate_stat_pair(stats, &gate.unit);
            let pss = if gate.gate_id == GATE_IDLE_RSS_ID {
                format!(", {}", format_pss_status(gate))
            } else {
                String::new()
            };
            Some(format!(
                "{label} (`{}`: **{status}**, {summary}{pss})",
                gate.gate_id
            ))
        }
    }
}

fn format_cold_start_section4_status(
    gate: Option<&GateMeasurement>,
    outcome: AppGateOutcome,
    software_rasterizer: bool,
) -> String {
    match (gate, outcome) {
        (None, _) => "Not yet measured".to_owned(),
        (Some(_), AppGateOutcome::Skipped) => {
            format!("Not yet measured (`{GATE_COLD_START_ID}` skipped)")
        }
        (Some(g), AppGateOutcome::FailedUnmeasured) => format!(
            "**FAIL** (unmeasured — {}; `{GATE_COLD_START_ID}`)",
            sanitize_md_table_cell(&g.notes)
        ),
        (Some(g), AppGateOutcome::FailedIncomplete) => {
            let summary = g.stats.map_or_else(
                || "0 samples".to_owned(),
                |s| format_gate_stat_pair(s, &g.unit),
            );
            format!(
                "**FAIL** (incomplete — {}; {summary}; cue: `SHALE_BENCH_READY_FILE`, `{GATE_COLD_START_ID}`)",
                sanitize_md_table_cell(&g.notes)
            )
        }
        (Some(g), AppGateOutcome::Measured(status)) => {
            let summary = g.stats.map_or_else(
                || "0 samples".to_owned(),
                |s| format_gate_stat_pair(s, &g.unit),
            );
            if software_rasterizer {
                format!(
                    "**{status}** (software rasterizer CI ceiling; hardware GPU not yet measured): {summary}; cue: `SHALE_BENCH_READY_FILE` (`{GATE_COLD_START_ID}`)"
                )
            } else {
                format!(
                    "**{status}** (native hardware GPU): {summary}; cue: `SHALE_BENCH_READY_FILE` (`{GATE_COLD_START_ID}`)"
                )
            }
        }
    }
}

fn format_idle_rss_section4_status(
    gate: Option<&GateMeasurement>,
    outcome: AppGateOutcome,
    software_rasterizer: bool,
) -> String {
    match (gate, outcome) {
        (None, _) => "Not yet measured".to_owned(),
        (Some(_), AppGateOutcome::Skipped) => {
            format!("Not yet measured (`{GATE_IDLE_RSS_ID}` skipped)")
        }
        (Some(g), AppGateOutcome::FailedUnmeasured) => format!(
            "**FAIL** (unmeasured — {}; PSS not yet measured, `{GATE_IDLE_RSS_ID}`)",
            sanitize_md_table_cell(&g.notes)
        ),
        (Some(g), AppGateOutcome::FailedIncomplete) => {
            let summary = g.stats.map_or_else(
                || "0 samples".to_owned(),
                |s| format_gate_stat_pair(s, &g.unit),
            );
            let pss = format_pss_status(g);
            format!(
                "**FAIL** (incomplete — {}; RSS {summary}; {pss}; `{GATE_IDLE_RSS_ID}`)",
                sanitize_md_table_cell(&g.notes)
            )
        }
        (Some(g), AppGateOutcome::Measured(status)) => {
            let summary = g.stats.map_or_else(
                || "0 samples".to_owned(),
                |s| format_gate_stat_pair(s, &g.unit),
            );
            let pss = format_pss_status(g);
            if software_rasterizer {
                format!(
                    "**{status}** (software rasterizer CI ceiling, empty window; hardware GPU not yet measured): RSS {summary}; {pss} (`{GATE_IDLE_RSS_ID}`)"
                )
            } else {
                format!(
                    "**{status}** (native hardware GPU, empty window): RSS {summary}; {pss} (`{GATE_IDLE_RSS_ID}`)"
                )
            }
        }
    }
}

/// Formats the idle CPU status cell. Unlike cold start and RSS, `gate9c_idle_cpu` is evaluated
/// against the CI budget even on native hardware, so the cell names that budget and reports the
/// stricter desktop target shown in the same row separately.
fn format_idle_cpu_section4_status(
    gate: Option<&GateMeasurement>,
    outcome: AppGateOutcome,
    software_rasterizer: bool,
    desktop_max_pct: f64,
) -> String {
    match (gate, outcome) {
        (None, _) => "Not yet measured".to_owned(),
        (Some(_), AppGateOutcome::Skipped) => {
            format!("Not yet measured (`{GATE_IDLE_CPU_ID}` skipped)")
        }
        (Some(g), AppGateOutcome::FailedUnmeasured) => format!(
            "**FAIL** (unmeasured — {}; `{GATE_IDLE_CPU_ID}`)",
            sanitize_md_table_cell(&g.notes)
        ),
        (Some(g), AppGateOutcome::FailedIncomplete) => {
            let summary = g.stats.map_or_else(
                || "0 samples".to_owned(),
                |s| format_gate_stat_pair(s, &g.unit),
            );
            format!(
                "**FAIL** (incomplete — {}; {summary}; `{GATE_IDLE_CPU_ID}`)",
                sanitize_md_table_cell(&g.notes)
            )
        }
        (Some(g), AppGateOutcome::Measured(status)) => {
            let summary = g.stats.map_or_else(
                || "0 samples".to_owned(),
                |s| format_gate_stat_pair(s, &g.unit),
            );
            let env_label = if software_rasterizer {
                "software rasterizer CI"
            } else {
                "native hardware GPU"
            };
            let desktop_result = match g.stats {
                Some(stats) if !software_rasterizer => {
                    // The target is a maximum, so require p95 (not only the median) to be below it.
                    let verdict = if stats.p95 < desktop_max_pct {
                        "met"
                    } else {
                        "**not met**"
                    };
                    format!("{verdict} (p95 {:.2}%)", stats.p95)
                }
                _ => "not yet measured on hardware GPU".to_owned(),
            };
            format!(
                "**{status}** ({env_label}) against CI budget `{}`: {summary}; desktop target `< {desktop_max_pct:.1}%`: {desktop_result} (`{GATE_IDLE_CPU_ID}`)",
                g.budget_label
            )
        }
    }
}

/// Formats a [`CiSuiteReport`] as a complete, honest `BENCHMARKS.md` document.
#[must_use]
pub fn format_ci_markdown(report: &CiSuiteReport) -> String {
    let hw = &report.hardware;
    let mut md = String::with_capacity(4096);

    let gate9a = find_gate(report, GATE_COLD_START_ID);
    let gate9b = find_gate(report, GATE_IDLE_RSS_ID);
    let gate9c = find_gate(report, GATE_IDLE_CPU_ID);
    let app_gates = [gate9a, gate9b, gate9c];
    let software_rasterizer = report_uses_software_rasterizer(report, &app_gates);

    let outcome9a = classify_app_gate(gate9a);
    let outcome9b = classify_app_gate(gate9b);
    let outcome9c = classify_app_gate(gate9c);
    let app_gate_specs = [
        ("Cold Start to First Frame", gate9a, outcome9a),
        ("Idle Memory RSS (Empty Window)", gate9b, outcome9b),
        ("Idle CPU (Background)", gate9c, outcome9c),
    ];

    let any_app_measured = app_gate_specs.iter().any(|(_, _, outcome)| {
        matches!(
            outcome,
            AppGateOutcome::Measured(_) | AppGateOutcome::FailedIncomplete
        )
    });
    let any_app_enabled = app_gate_specs
        .iter()
        .any(|(_, _, outcome)| !matches!(outcome, AppGateOutcome::Skipped));

    let app_gate_entries: Vec<String> = app_gate_specs
        .iter()
        .filter_map(|(label, gate, outcome)| {
            gate.and_then(|g| format_app_gate_scope_entry(label, g, *outcome))
        })
        .collect();
    let skipped_app_ids: Vec<&str> = app_gate_specs
        .iter()
        .filter_map(|(_, gate, outcome)| {
            matches!(outcome, AppGateOutcome::Skipped)
                .then(|| gate.map(|g| g.gate_id.as_str()))
                .flatten()
        })
        .collect();

    md.push_str("# Shale Performance Benchmarks\n\n");
    md.push_str("All numbers below are real measurements captured directly by `shale-bench`.\n\n");

    if any_app_measured {
        let env_desc = if software_rasterizer {
            "under a software rasterizer (e.g., Xvfb/Lavapipe)"
        } else {
            "on native hardware GPU"
        };
        let _ = write!(
            md,
            "**Measurement Scope:** Section 1 reports **headless library and storage microbenchmarks**, headless GPUI CPU render/interaction proxies (`gate8a`–`gate8c`), release binary size, and **real-binary app runtime gates executed {env_desc}**: {}. ",
            app_gate_entries.join("; ")
        );
        if !skipped_app_ids.is_empty() {
            let skipped_list = skipped_app_ids
                .iter()
                .map(|id| format!("`{id}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(
                md,
                "Skipped app runtime gates ({skipped_list}) remain **not yet measured**. "
            );
        }
        md.push_str(
            "Startup readiness uses the `SHALE_BENCH_READY_FILE` cue (GPUI next-frame callback; does not establish visible history hydration or display scanout), and `gate9b_idle_rss` measures an empty window rather than a loaded 50-chat workspace. ",
        );
        if software_rasterizer {
            md.push_str(
                "Native hardware-GPU cold start and empty-window RSS, loaded full-GUI working-set RAM (50 chats × 500 messages), hardware GPU scroll/token-to-pixel/glyph latency (dropped frames or scanout), PSS when unavailable on the host, and third-party competitor baselines remain **not yet measured** and are tracked alongside measured app gates in Section 4.\n\n",
            );
        } else {
            md.push_str(
                "Loaded full-GUI working-set RAM (50 chats × 500 messages), hardware GPU scroll/token-to-pixel/glyph latency (dropped frames or scanout), PSS when unavailable on the host, and third-party competitor baselines remain **not yet measured** and are tracked alongside measured app gates in Section 4.\n\n",
            );
        }
    } else if any_app_enabled {
        let _ = write!(
            md,
            "**Measurement Scope:** Section 1 reports **headless library and storage microbenchmarks**, headless GPUI CPU render/interaction proxies (`gate8a`–`gate8c`), and release binary size captured on the host disclosed below. Real-binary app runtime gates were enabled but **failed without verified measurements**: {}. Live full-GUI cold start, empty-window and loaded full-GUI application RAM, hardware GPU scroll/token-to-pixel/glyph latency, PSS, and third-party competitor baselines remain **not yet measured** and are detailed in Section 4.\n\n",
            app_gate_entries.join("; ")
        );
    } else {
        md.push_str(
            "**Measurement Scope:** Section 1 reports **headless library and storage microbenchmarks**, headless GPUI CPU render/interaction proxies (`gate8a`–`gate8c`), and release binary size captured on the host disclosed below; real-binary app runtime gates (`gate9a`–`gate9c`) were skipped in this run. ",
        );
        md.push_str(
            "They do **not** measure live full-GUI cold start, empty-window or loaded full-GUI application RAM (GPUI runtime, fonts, text layout, GPU textures/buffers), ",
        );
        md.push_str(
            "hardware GPU scroll/token-to-pixel/glyph latency (dropped frames or display scanout), ",
        );
        md.push_str(
            "or third-party competitor baselines. Hardware-dependent GUI and cross-application metrics ",
        );
        md.push_str(
            "are listed separately in Section 4 as **not yet measured** until captured on real desktop GPU hardware.\n\n",
        );
    }

    md.push_str("## Host & Build Environment Disclosure\n\n");
    md.push_str("| Property | Value |\n");
    md.push_str("| --- | --- |\n");
    let _ = writeln!(md, "| Timestamp (UTC) | `{}` |", hw.timestamp_utc);
    let _ = writeln!(md, "| Operating System | {} (`{}`) |", hw.os, hw.kernel);
    let _ = writeln!(md, "| Architecture | `{}` |", hw.arch);
    let _ = writeln!(md, "| CPU | {} |", hw.cpu_summary());
    let _ = writeln!(md, "| System RAM | {} MiB |", hw.total_ram_mb);
    let _ = writeln!(md, "| Graphics / Display | {} |", hw.gpu_and_display);
    let _ = writeln!(md, "| Rust Toolchain | `{}` |", hw.rustc_version);
    let _ = writeln!(md, "| Build Profile | `{}` |", hw.build_profile);
    let _ = writeln!(md, "| Deterministic Seed | `0x{:016X}` |\n", report.seed);
    md.push_str(
        "> Interpret all timings and memory figures strictly in the context of the host hardware and graphics environment disclosed above.\n\n",
    );

    if any_app_enabled {
        md.push_str("## 1. Deterministic CI & Real-Binary App Runtime Gates\n\n");
    } else {
        md.push_str(
            "## 1. Deterministic Headless CI Gates (Library & Storage Microbenchmarks)\n\n",
        );
    }
    md.push_str("| Gate | Workload | Budget | p50 | p95 | p99 | Max | Status | Notes |\n");
    md.push_str("| --- | --- | --- | ---: | ---: | ---: | ---: | :---: | --- |\n");

    for g in &report.gates {
        let (p50, p95, p99, max) = match g.stats {
            Some(s) if s.count == 1 => (
                format!("{:.2} {}", s.p50, g.unit),
                "—".to_owned(),
                "—".to_owned(),
                format!("{:.2} {}", s.max, g.unit),
            ),
            Some(s) => (
                format!("{:.3} {}", s.p50, g.unit),
                format!("{:.3} {}", s.p95, g.unit),
                format!("{:.3} {}", s.p99, g.unit),
                format!("{:.3} {}", s.max, g.unit),
            ),
            None => (
                "—".to_owned(),
                "—".to_owned(),
                "—".to_owned(),
                "—".to_owned(),
            ),
        };
        let _ = writeln!(
            md,
            "| **{}** | {} | `{}` | {} | {} | {} | {} | **{}** | {} |",
            g.title,
            g.workload,
            g.budget_label,
            p50,
            p95,
            p99,
            max,
            g.status,
            markdown_table_cell(&g.notes)
        );
    }

    if !report.latency_buckets.is_empty() {
        md.push_str("\n### Latency by Workload Bucket\n\n");
        md.push_str("| Gate | Bucket | Samples | p50 | p95 | Max | Status |\n");
        md.push_str("| --- | --- | ---: | ---: | ---: | ---: | :---: |\n");
        for bucket in &report.latency_buckets {
            let _ = writeln!(
                md,
                "| `{}` | {} | {} | {:.3} ms | {:.3} ms | {:.3} ms | {} |",
                bucket.gate_id,
                bucket.name,
                bucket.stats.count,
                bucket.stats.p50,
                bucket.stats.p95,
                bucket.stats.max,
                bucket.status_label()
            );
        }
    }

    md.push_str("\n### Methodology & Scope Notes\n\n");
    md.push_str(
        "- **Store Working-Set RSS (Headless)**: Runs `shale-bench working-set-probe` in an isolated child process that only calls `Store::list_conversations` and `Store::load_tree`. It does **not** initialize GPUI, load fonts, run text layout, or allocate GPU buffers; full-GUI application RAM with 50 chats × 500 messages loaded is **not yet measured**.\n",
    );
    md.push_str(
        "- **4-Way Arena Flush CPU, Tokens Dropped (Headless)**: Measures only headless 8 ms coalescer flush CPU (string append + incremental Markdown block splitting) and verifies dropped *tokens* against a local mock SSE server. It does **not** measure end-to-end token-to-pixel latency or UI dropped frames; both are **not yet measured**.\n",
    );
    md.push_str(
        "- **Buckets and passes**: Gates 2 and 8a-8c split their work into the buckets listed above. Every enforced bucket must meet its ceilings; the 20 KB and 50 KB replies of Gate 8b are only reported. The same work is repeated and the shortest time of each sample is kept, because other programs on a busy machine can only make a sample slower.\n",
    );
    md.push_str(
        "- **Core & Storage Microbenchmarks**: `ConversationTree` load/switch, SQLite FTS5 search, Local Knowledge Base hybrid search, and the shareable HTML export time headless `shale-core` and `shale-store` crate paths directly without GUI rendering.\n",
    );
    md.push_str(
        "- **Headless GPUI Proxies (`gate8a`–`gate8c`)**: Measure CPU-side GPUI input, layout and paint in a headless `TestAppContext` without GPU presentation or display scanout. Gate 8a scrolls a mixed thread with wheel events, 8b streams into replies of up to 50 KB up to the frame that shows the text (without the wait of up to 8 ms in the stream coalescer), and 8c sends real key events; hardware GPU scroll pacing, end-to-end token-to-pixel latency, and hardware keystroke-to-glyph latency remain **not yet measured**. The app fades new text in over 280 ms of real time. 8b sends its deltas back to back instead of every 8 ms or more, so more pieces fade at once than in the app, and the first frame that holds the text paints it almost transparent.\n",
    );
    if any_app_measured {
        let env_label = if software_rasterizer {
            "a software rasterizer (e.g., Xvfb/Lavapipe)"
        } else {
            "native hardware GPU"
        };
        let pss_note = match gate9b.and_then(|g| extract_pss_summary(&g.notes)) {
            Some(pss) => format!("PSS was captured on this host ({pss})"),
            None => format!(
                "PSS remains **not yet measured** ({})",
                missing_pss_reason(gate9b)
            ),
        };
        let _ = writeln!(
            md,
            "- **Real-Binary App Runtime Gates (`gate9a`–`gate9c`)**: Executed under {env_label} using isolated blank profiles. Cold-start timing stops at the `SHALE_BENCH_READY_FILE` cue (GPUI's `on_next_frame` callback; it does not establish visible history hydration or display scanout). `gate9b_idle_rss` samples the settled empty-window process tree rather than a loaded 50-chat workspace; {pss_note}."
        );
    } else if any_app_enabled {
        md.push_str(
            "- **Real-Binary App Runtime Gates (`gate9a`–`gate9c`)**: Enabled, but failed without verified samples (see Section 1 gate notes for the reason). Cold start is defined by the `SHALE_BENCH_READY_FILE` readiness cue; live cold start, idle RSS/PSS, and idle CPU remain **not yet measured**.\n",
        );
    } else {
        md.push_str(
            "- **Real-Binary App Runtime Gates (`gate9a`–`gate9c`)**: Skipped in this run (`--app-gates` not enabled or display/binary unavailable); live cold start (`SHALE_BENCH_READY_FILE`), empty-window idle RSS/PSS, and background idle CPU remain **not yet measured**.\n",
        );
    }

    md.push_str("\n## 2. 4-Way Parallel Arena SSE Stream Telemetry (Headless)\n\n");
    md.push_str(
        "Headless `shale-providers` + `shale-core::markdown` telemetry against the local deterministic mock SSE server (no GPU layout or painting):\n\n",
    );
    md.push_str("| Column | Model | Tokens | Coalesced Flushes | Markdown Blocks | TTFT (ms) | Total (ms) | Stream Rate (tok/s) |\n");
    md.push_str("| :---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for col in &report.arena_detail.columns {
        let _ = writeln!(
            md,
            "| {} | `{}` | {} | {} | {} | {} | {} | {:.1} |",
            col.column_index + 1,
            col.model_id,
            col.token_chunks_received,
            col.coalesced_flushes,
            col.markdown_blocks_parsed,
            col.latency.ttft_ms,
            col.latency.total_ms,
            col.latency.tokens_per_sec,
        );
    }

    let kd = &report.knowledge_detail;
    let corpus_mib = (kd.corpus_bytes as f64) / (1024.0 * 1024.0);
    let db_mib = (kd.db_bytes as f64) / (1024.0 * 1024.0);
    md.push_str("\n## 3. Local Knowledge Base Indexing & Hybrid Search Telemetry (Headless)\n\n");
    md.push_str("| Metric | Value |\n");
    md.push_str("| --- | ---: |\n");
    let _ = writeln!(
        md,
        "| Documents Indexed | {} ({} `.md`, {} `.rs`, {} `.ts`, {} `.txt`) |",
        kd.files_indexed, kd.markdown_docs, kd.rust_docs, kd.typescript_docs, kd.plaintext_docs
    );
    let _ = writeln!(md, "| Chunks Written | {} |", kd.chunks_written);
    let _ = writeln!(
        md,
        "| Corpus / Index Size | {:.2} MiB corpus / {:.2} MiB SQLite+WAL |",
        corpus_mib, db_mib
    );
    let _ = writeln!(md, "| Indexing Wall Time | {:.1} ms |", kd.index_elapsed_ms);
    let _ = writeln!(
        md,
        "| Indexing Throughput | {:.1} docs/sec ({:.1} chunks/sec) |",
        kd.index_docs_per_sec, kd.index_chunks_per_sec
    );
    let _ = writeln!(
        md,
        "| Hybrid Queries (BM25 + Vector RRF) | {}/{} with hits ({} cited passages) |",
        kd.queries_with_hits, kd.query_count, kd.total_passages_returned
    );
    let _ = writeln!(
        md,
        "| Hybrid Query Latency (p50 / p95 / p99 / max) | {:.3} / {:.3} / {:.3} / {:.3} ms |",
        kd.query_latency_ms.p50,
        kd.query_latency_ms.p95,
        kd.query_latency_ms.p99,
        kd.query_latency_ms.max
    );

    if any_app_enabled {
        md.push_str("\n## 4. Full-GUI Desktop & Cross-Application Targets\n\n");
    } else {
        md.push_str("\n## 4. Unmeasured Full-GUI Desktop & Cross-Application Targets\n\n");
    }

    if any_app_measured {
        if software_rasterizer {
            let _ = writeln!(
                md,
                "Real-binary app runtime gates ran under a **software rasterizer** (`{}`) in this report using the `SHALE_BENCH_READY_FILE` readiness cue (GPUI next-frame hook). Their software-rasterizer CI results are reflected in the Status column below, while native hardware-GPU cold start/idle RSS, loaded full-GUI working-set RAM, hardware GPU scroll/streaming/glyph latency, PSS when unavailable, and third-party competitor baselines remain **not yet measured**:\n",
                hw.gpu_and_display
            );
        } else {
            let _ = writeln!(
                md,
                "Real-binary app runtime gates ran on **native hardware GPU** (`{}`) in this report using the `SHALE_BENCH_READY_FILE` readiness cue (GPUI next-frame hook; does not establish visible history hydration or display scanout). Their measured results (including PASS/FAIL outcomes) are reflected in the Status column below. Remaining desktop metrics not covered by this run — loaded full-GUI working-set RAM, hardware GPU scroll/streaming/glyph latency, PSS when unavailable on the host, and third-party competitor baselines — remain **not yet measured**:\n",
                hw.gpu_and_display
            );
        }
    } else if any_app_enabled {
        md.push_str(
            "Real-binary app runtime gates (`gate9a`–`gate9c`) were enabled in this run, but **failed before collecting verified measurements**. Their failure reasons are reflected below; live desktop targets and third-party competitor baselines remain **not yet measured**:\n\n",
        );
    } else {
        md.push_str(
            "Real-binary app runtime gates (`gate9a`–`gate9c`) were skipped in this run, and third-party desktop clients are not benchmarked by `shale-bench ci`. **None of the live full-GUI metrics or Electron competitor baselines below have been measured yet**, and no claims are made for them until captured with `--app-gates` / `shale-bench compare` on real Metal (macOS) or hardware Vulkan/DirectX (Linux/Windows) workstations:\n\n",
        );
    }

    let cold_start_status =
        format_cold_start_section4_status(gate9a, outcome9a, software_rasterizer);
    let idle_rss_status = format_idle_rss_section4_status(gate9b, outcome9b, software_rasterizer);
    let idle_cpu_status = format_idle_cpu_section4_status(
        gate9c,
        outcome9c,
        software_rasterizer,
        report.desktop_budgets.idle_cpu_max_pct,
    );

    md.push_str(
        "| Metric | Design Target | Status | Competitor Baseline | Measurement Command |\n",
    );
    md.push_str("| --- | --- | :---: | --- | --- |\n");
    let _ = writeln!(
        md,
        "| Cold start to first frame | `p50 < {:.0} ms` | {cold_start_status} | Run `shale-bench compare` on target hardware | `cargo run --release -p shale-bench -- compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv` |",
        report.desktop_budgets.cold_start_p50_ms
    );
    let _ = writeln!(
        md,
        "| Idle full process-tree RSS / PSS | `p50 < {:.0} MiB` | {idle_rss_status} | Run `shale-bench compare` on target hardware | Sums main + all Electron renderer/GPU/utility child processes |",
        report.desktop_budgets.idle_tree_rss_p50_mib
    );
    let _ = writeln!(
        md,
        "| Full-GUI working-set RAM (50 chats × 500 msgs, incl. GPUI/fonts/GPU) | `< {:.0} MiB` | Not yet measured | Not yet measured | Measure live GUI process tree on desktop hardware |",
        report.budgets.working_set_rss_max_mib
    );
    md.push_str(
        "| Token-to-pixel streaming latency & 4-way Arena dropped frames | `< 1 frame` / `0 dropped frames` | Not yet measured | Not yet measured | Requires live GPU frame-timing instrumentation on desktop hardware |\n",
    );
    let _ = writeln!(
        md,
        "| 10,000-message GPU scroll frame pacing | `p50 < {:.1} ms` (`p95 < {:.1} ms`) | Not yet measured on hardware GPU (headless GPUI CPU proxy in `gate8a_scroll_10k_frame_pacing`) | Run on hardware Metal/Vulkan/DirectX display | `cargo run --release -p shale-bench -- native-latency --messages 10000 --per-chat 10000 --out-json native_latency.json --out-md native_latency.md` |",
        report.desktop_budgets.scroll_frame_p50_ms, report.desktop_budgets.scroll_frame_p95_ms
    );
    let _ = writeln!(
        md,
        "| Token arrival to pixels | `p95 < {:.1} ms` (< 1 frame @ 120 Hz) | Not yet measured on hardware GPU (headless GPUI CPU proxy in `gate8b_token_to_pixels`) | Not yet measured | `cargo run --release -p shale-bench -- ci --fail-on-budget` |",
        report.desktop_budgets.token_to_pixels_p95_ms
    );
    let _ = writeln!(
        md,
        "| Keystroke to glyph | `p95 < {:.1} ms` | Not yet measured on hardware GPU (headless GPUI CPU proxy in `gate8c_keystroke_to_glyph`) | Not yet measured | `cargo run --release -p shale-bench -- native-latency --out-json native_latency.json --out-md native_latency.md` |",
        report.desktop_budgets.keystroke_to_glyph_p95_ms
    );
    let _ = writeln!(
        md,
        "| Idle CPU (background) | `< {:.1}%` (~0%) | {idle_cpu_status} | Not yet measured | `cargo run --release -p shale-bench -- ci --app-gates --fail-on-budget` |\n",
        report.desktop_budgets.idle_cpu_max_pct
    );

    md.push_str("### Reproducing Benchmarks Locally\n\n");
    md.push_str("```bash\n");
    md.push_str("# 1. Run all 14 CI performance gates (gates 9a-9c launch the release app and need a display)\n");
    md.push_str("cargo build --release -p shale-app\n");
    md.push_str("cargo run --release -p shale-bench -- ci --app-gates --out-md BENCHMARKS.md --out-csv bench_results.csv --fail-on-budget\n\n");
    md.push_str("# 2. Generate identical 1k / 10k / 100k SQLite, JSON, and ChatGPT archives\n");
    md.push_str(
        "cargo run --release -p shale-bench -- seed --preset all --out-dir ./bench-corpus\n\n",
    );
    md.push_str("# 3. Launch deterministic 80 tok/s OpenAI-compatible mock SSE server\n");
    md.push_str(
        "cargo run --release -p shale-bench -- mock-server --port 11499 --tps 80 --ttft-ms 120\n\n",
    );
    md.push_str("# 4. Run 20-iteration cold-launch & full process-tree RSS/PSS comparison\n");
    md.push_str("cargo run --release -p shale-bench -- compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv\n\n");
    md.push_str("# 5. Measure native-window keystroke-to-present & 10k-thread scroll presentation latency\n");
    md.push_str("cargo run --release -p shale-bench -- native-latency --messages 10000 --per-chat 10000 --out-json native_latency.json --out-md native_latency.md\n");
    md.push_str("```\n");

    md
}

/// Formats a [`CiSuiteReport`] as RFC 4180 CSV.
#[must_use]
pub fn format_ci_csv(report: &CiSuiteReport) -> String {
    let hw = &report.hardware;
    let mut csv = String::with_capacity(2048);
    csv.push_str(
        "timestamp_utc,os,arch,cpu,build_profile,gate_id,title,unit,budget_limit,samples,min,p50,p95,p99,max,status,notes\n",
    );

    for g in &report.gates {
        let (samples, min, p50, p95, p99, max) = match g.stats {
            Some(s) => (
                s.count.to_string(),
                format!("{:.4}", s.min),
                format!("{:.4}", s.p50),
                format!("{:.4}", s.p95),
                format!("{:.4}", s.p99),
                format!("{:.4}", s.max),
            ),
            None => (
                "0".to_owned(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            ),
        };

        let cols = [
            csv_escape(&hw.timestamp_utc),
            csv_escape(&hw.os),
            csv_escape(&hw.arch),
            csv_escape(&hw.cpu_summary()),
            csv_escape(&hw.build_profile),
            csv_escape(&g.gate_id),
            csv_escape(&g.title),
            csv_escape(&g.unit),
            format!("{:.4}", g.budget_limit),
            samples,
            min,
            p50,
            p95,
            p99,
            max,
            csv_escape(&g.status.to_string()),
            csv_escape(&g.notes),
        ];
        csv.push_str(&cols.join(","));
        csv.push('\n');
    }

    csv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_table_cell_keeps_multi_line_app_output_in_one_row() {
        assert_eq!(
            markdown_table_cell("run 1 exited:\npanic | here\r\nend"),
            "run 1 exited:<br>panic \\| here<br>end"
        );
    }

    #[test]
    fn release_binary_candidates_append_exe_suffix_on_windows() {
        let win = release_binary_candidates(Some("C:\\build\\target"), ".exe");
        assert!(
            win.iter()
                .any(|p| p.ends_with(Path::new("release").join("shale.exe")))
        );
        assert!(
            win.iter()
                .any(|p| p.ends_with(Path::new("release").join("shale-app.exe")))
        );

        let unix = release_binary_candidates(None, "");
        assert_eq!(
            unix,
            vec![
                PathBuf::from("target").join("release").join("shale"),
                PathBuf::from("target").join("release").join("shale-app"),
            ]
        );
    }

    #[test]
    fn resolve_bench_binary_respects_priority_and_cargo_build_dir_layout() -> Result<()> {
        let dir = TempDir::new()?;
        let explicit_bin = dir.path().join("explicit-bench");
        let env_bin = dir.path().join("env-bench");
        let self_bin = dir.path().join("shale-bench");
        fs::write(&explicit_bin, b"explicit")?;
        fs::write(&env_bin, b"env")?;
        fs::write(&self_bin, b"self")?;

        // 1. Explicit path beats SHALE_BENCH_BIN and current_exe.
        let resolved = resolve_bench_binary_with(
            Some(&explicit_bin),
            Some(&env_bin),
            Some(&self_bin),
            None,
            "",
            |_| true,
        );
        assert_eq!(resolved, Some(explicit_bin));

        // 2. SHALE_BENCH_BIN beats current_exe when explicit is absent.
        let resolved =
            resolve_bench_binary_with(None, Some(&env_bin), Some(&self_bin), None, "", |_| true);
        assert_eq!(resolved, Some(env_bin));

        // 3. current_exe is used when it accepts working-set-probe.
        let resolved = resolve_bench_binary_with(None, None, Some(&self_bin), None, "", |_| true);
        assert_eq!(resolved, Some(self_bin));

        // 4. Nested Cargo build-dir layout (`target/debug/build/shale-bench/<hash>/out/<test>`)
        //    walks ancestors to locate `target/debug/shale-bench.exe`.
        let nested_out = dir
            .path()
            .join("target")
            .join("debug")
            .join("build")
            .join("shale-bench")
            .join("deadbeef")
            .join("out");
        fs::create_dir_all(&nested_out)?;
        let test_exe = nested_out.join("bench_suite-deadbeef.exe");
        let debug_bench = dir
            .path()
            .join("target")
            .join("debug")
            .join("shale-bench.exe");
        fs::write(&test_exe, b"test")?;
        fs::write(&debug_bench, b"bench")?;

        let resolved =
            resolve_bench_binary_with(None, None, Some(&test_exe), None, ".exe", |_| false);
        assert_eq!(resolved, Some(debug_bench));

        // 5. CARGO_TARGET_DIR fallback finds target/{debug,release}/shale-bench.
        let isolated_dir = TempDir::new()?;
        let target_dir = isolated_dir.path().join("custom-target");
        let release_dir = target_dir.join("release");
        fs::create_dir_all(&release_dir)?;
        let release_bench = release_dir.join("shale-bench");
        fs::write(&release_bench, b"release")?;

        let unrelated_exe = isolated_dir.path().join("unrelated-runner");
        fs::write(&unrelated_exe, b"other")?;
        let resolved = resolve_bench_binary_with(
            None,
            None,
            Some(&unrelated_exe),
            Some(&target_dir),
            "",
            |_| false,
        );
        assert_eq!(resolved, Some(release_bench));
        Ok(())
    }

    #[test]
    fn fts5_queries_find_what_each_bucket_promises() -> Result<()> {
        // The smallest corpus whose hits are checked. Timings of a debug build mean nothing.
        let mut config = CiRunConfig::default().with_message_scale(MIN_MESSAGES_FOR_EXPECTED_HITS);
        config.latency_passes = 1;
        config.budgets.fts5_100k_p50_ms = f64::MAX;
        config.budgets.fts5_100k_p95_ms = f64::MAX;
        let (gate, buckets) = bench_sqlite_fts5(&config)?;
        assert_eq!(gate.status, GateStatus::Pass, "{}", gate.notes);
        assert_eq!(buckets.len(), 6);
        Ok(())
    }

    #[test]
    fn bench_release_binary_size_enforces_compressed_and_raw_caps() -> Result<()> {
        let dir = TempDir::new()?;
        let bin = dir.path().join("shale-mock");
        // 100 KiB of repeated bytes compresses to well under 1 KiB.
        fs::write(&bin, vec![0x42u8; 100_000])?;

        let mut cfg = CiRunConfig {
            binary_path: Some(bin),
            ..CiRunConfig::default()
        };
        cfg.budgets.release_binary_max_bytes = 5_000;
        cfg.budgets.release_binary_raw_max_bytes = 200_000;
        let pass = bench_release_binary_size(&cfg);
        assert_eq!(pass.status, GateStatus::Pass);
        assert!(pass.notes.contains("compressed"));
        assert!(pass.notes.contains("raw"));

        // Exceeds raw sanity cap even though compressed size is tiny.
        cfg.budgets.release_binary_raw_max_bytes = 50_000;
        let raw_fail = bench_release_binary_size(&cfg);
        assert_eq!(raw_fail.status, GateStatus::Fail);

        // Exceeds compressed download cap while under raw sanity cap.
        cfg.budgets.release_binary_raw_max_bytes = 200_000;
        cfg.budgets.release_binary_max_bytes = 10;
        let comp_fail = bench_release_binary_size(&cfg);
        assert_eq!(comp_fail.status, GateStatus::Fail);

        Ok(())
    }

    fn sample_hardware(os: &str, gpu_and_display: &str) -> HardwareInfo {
        HardwareInfo {
            timestamp_utc: "2026-12-19T18:00:00Z".to_owned(),
            os: os.to_owned(),
            kernel: "test-kernel".to_owned(),
            arch: "aarch64".to_owned(),
            cpu_model: "Apple M1 Max".to_owned(),
            logical_cores: 10,
            total_ram_mb: 65_536,
            gpu_and_display: gpu_and_display.to_owned(),
            rustc_version: "rustc 1.100.1".to_owned(),
            build_profile: "release".to_owned(),
        }
    }

    fn sample_report(hardware: HardwareInfo, gates: Vec<GateMeasurement>) -> CiSuiteReport {
        CiSuiteReport {
            hardware,
            seed: DEFAULT_SEED,
            gates,
            latency_buckets: Vec::new(),
            arena_detail: ArenaThroughputReport {
                columns: Vec::new(),
                total_tokens_received: 800,
                expected_total_tokens: 800,
                dropped_tokens: 0,
                exact_content_match: true,
                wall_time_ms: 2_500.0,
                aggregate_tokens_per_sec: 320.0,
                flush_cpu_stats_ms: SummaryStats::single(0.01),
                total_flushes: 320,
                total_markdown_blocks_parsed: 330,
            },
            knowledge_detail: KnowledgeBenchDetail {
                doc_count: 1_000,
                files_indexed: 1_000,
                files_skipped: 0,
                chunks_written: 1_200,
                index_elapsed_ms: 1_000.0,
                index_docs_per_sec: 1_000.0,
                index_chunks_per_sec: 1_200.0,
                corpus_bytes: 2_000_000,
                db_bytes: 12_000_000,
                query_count: 30,
                queries_with_hits: 30,
                total_passages_returned: 240,
                markdown_docs: 300,
                rust_docs: 300,
                typescript_docs: 200,
                plaintext_docs: 200,
                query_latency_ms: SummaryStats::single(4.2),
            },
            budgets: CiBudgets::default(),
            desktop_budgets: DesktopBudgets::default(),
        }
    }

    fn section4_row<'a>(md: &'a str, metric_prefix: &str) -> &'a str {
        let sec4 = md
            .split("## 4.")
            .nth(1)
            .expect("Section 4 must be present in markdown");
        sec4.lines()
            .find(|line| line.starts_with(&format!("| {metric_prefix} |")))
            .unwrap_or_else(|| panic!("missing Section 4 row starting with '| {metric_prefix} |'"))
    }

    fn assert_section4_table_has_five_columns(md: &str) {
        let sec4 = md.split("## 4.").nth(1).expect("Section 4 present");
        let table_lines: Vec<&str> = sec4
            .lines()
            .skip_while(|line| !line.starts_with("| Metric |"))
            .take_while(|line| line.starts_with('|'))
            .collect();
        assert!(
            table_lines.len() >= 10,
            "expected header + separator + 8 metric rows in Section 4, got {}",
            table_lines.len()
        );
        for line in table_lines {
            let unescaped_pipes = line.matches('|').count() - line.matches("\\|").count();
            assert_eq!(
                unescaped_pipes, 6,
                "every Section 4 table row must have 5 columns (6 pipes): {line}"
            );
        }
    }

    #[test]
    fn format_ci_markdown_reflects_measured_failed_native_app_gates_and_unavailable_pss() {
        let gates = vec![
            GateMeasurement {
                gate_id: GATE_COLD_START_ID.to_owned(),
                title: "Cold Start to First Frame".to_owned(),
                workload: "7 isolated launches of `target/release/shale`".to_owned(),
                unit: "ms".to_owned(),
                budget_label: "p50 < 150 ms".to_owned(),
                budget_limit: 150.0,
                stats: Some(SummaryStats::from_samples(&[
                    155.40, 157.10, 158.90, 159.37, 162.50, 363.44, 450.24,
                ])),
                status: GateStatus::Fail,
                notes: "7/7 verified via SHALE_BENCH_READY_FILE (native hardware GPU)".to_owned(),
            },
            GateMeasurement {
                gate_id: GATE_IDLE_RSS_ID.to_owned(),
                title: "Idle Memory RSS (Empty Window)".to_owned(),
                workload: "7 runs, full process tree after 5000 ms settle".to_owned(),
                unit: "MiB".to_owned(),
                budget_label: "p50 < 50 MiB".to_owned(),
                budget_limit: 50.0,
                stats: Some(SummaryStats::from_samples(&[
                    70.64, 70.68, 70.70, 70.75, 70.82, 70.95, 71.00,
                ])),
                status: GateStatus::Fail,
                notes: "7/7 runs sampled; PSS n/a; settled 5000 ms (native hardware GPU)".to_owned(),
            },
            GateMeasurement {
                gate_id: GATE_IDLE_CPU_ID.to_owned(),
                title: "Idle CPU (Background)".to_owned(),
                workload: "7 runs, 4000 ms idle window after 5000 ms settle".to_owned(),
                unit: "%".to_owned(),
                budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
                budget_limit: 5.0,
                stats: Some(SummaryStats::from_samples(&[
                    0.18, 0.20, 0.22, 0.25, 0.28, 0.35, 0.40,
                ])),
                status: GateStatus::Pass,
                notes: "7/7 runs sampled over 4000 ms idle window after 5000 ms settle (hardware target: < 1.0% / ~0%)".to_owned(),
            },
        ];

        let report = sample_report(
            sample_hardware("macOS 26.6.2", "Apple M1 Max (Metal, built-in Retina)"),
            gates,
        );
        let md = format_ci_markdown(&report);

        assert_section4_table_has_five_columns(&md);
        assert!(
            !md.to_ascii_lowercase().contains("120 fps"),
            "must never claim unmeasured 120 FPS"
        );
        assert!(md.contains("## 1. Deterministic CI & Real-Binary App Runtime Gates"));
        assert!(md.contains("## 4. Full-GUI Desktop & Cross-Application Targets"));
        assert!(!md.contains("## 4. Unmeasured Full-GUI Desktop & Cross-Application Targets"));

        // Scope paragraph reports exact app gates, results, readiness cue, and unavailable PSS.
        let scope_line = md
            .lines()
            .find(|l| l.starts_with("**Measurement Scope:**"))
            .expect("scope paragraph present");
        assert!(scope_line.contains("on native hardware GPU"));
        assert!(scope_line.contains("gate9a_cold_start_first_frame"));
        assert!(scope_line.contains("159.37 ms"));
        assert!(scope_line.contains("gate9b_idle_rss"));
        assert!(scope_line.contains("70.75 MiB"));
        assert!(scope_line.contains("PSS not yet measured"));
        assert!(scope_line.contains("gate9c_idle_cpu"));
        assert!(scope_line.contains("0.25%"));
        assert!(scope_line.contains("SHALE_BENCH_READY_FILE"));

        // Section 4 Cold start & Idle RSS rows must reflect measured FAIL status, not "Not yet measured".
        let cold_row = section4_row(&md, "Cold start to first frame");
        assert!(cold_row.contains("**FAIL** (native hardware GPU)"));
        assert!(cold_row.contains("159.37 ms"));
        assert!(cold_row.contains("n=7"));
        assert!(cold_row.contains("SHALE_BENCH_READY_FILE"));
        assert!(!cold_row.to_ascii_lowercase().contains("not yet measured"));

        let rss_row = section4_row(&md, "Idle full process-tree RSS / PSS");
        assert!(rss_row.contains("**FAIL** (native hardware GPU, empty window)"));
        assert!(rss_row.contains("RSS p50 70.75 MiB"));
        assert!(rss_row.contains("n=7"));
        assert!(rss_row.contains("PSS not yet measured (unavailable on host)"));

        let cpu_row = section4_row(&md, "Idle CPU (background)");
        assert!(cpu_row.contains(
            "**PASS** (native hardware GPU) against CI budget `p50 < 2.0% & p95 < 5.0%`"
        ));
        assert!(cpu_row.contains("desktop target `< 1.0%`: met"));
        assert!(cpu_row.contains("0.25%"));
        assert!(cpu_row.contains("n=7"));

        // Unmeasured hardware-GPU / loaded-workspace / competitor metrics remain preserved.
        let ws_row = section4_row(
            &md,
            "Full-GUI working-set RAM (50 chats × 500 msgs, incl. GPUI/fonts/GPU)",
        );
        assert!(ws_row.contains("| Not yet measured | Not yet measured |"));

        let glyph_row = section4_row(&md, "Keystroke to glyph");
        assert!(glyph_row.contains("Not yet measured on hardware GPU"));
        assert!(glyph_row.contains("| Not yet measured |"));

        let token_row = section4_row(&md, "Token arrival to pixels");
        assert!(token_row.contains("Not yet measured on hardware GPU"));
        assert!(token_row.contains("| Not yet measured |"));

        let scroll_row = section4_row(&md, "10,000-message GPU scroll frame pacing");
        assert!(scroll_row.contains("Not yet measured on hardware GPU"));
    }

    #[test]
    fn format_ci_markdown_reflects_passing_native_app_gates_with_pss() {
        let gates = vec![
            GateMeasurement {
                gate_id: GATE_COLD_START_ID.to_owned(),
                title: "Cold Start to First Frame".to_owned(),
                workload: "5 isolated launches of `target/release/shale`".to_owned(),
                unit: "ms".to_owned(),
                budget_label: "p50 < 150 ms".to_owned(),
                budget_limit: 150.0,
                stats: Some(SummaryStats::from_samples(&[
                    105.0, 108.0, 110.2, 115.0, 120.4,
                ])),
                status: GateStatus::Pass,
                notes: "5/5 verified via SHALE_BENCH_READY_FILE (native hardware GPU)".to_owned(),
            },
            GateMeasurement {
                gate_id: GATE_IDLE_RSS_ID.to_owned(),
                title: "Idle Memory RSS (Empty Window)".to_owned(),
                workload: "5 runs, full process tree after 5000 ms settle".to_owned(),
                unit: "MiB".to_owned(),
                budget_label: "p50 < 50 MiB".to_owned(),
                budget_limit: 50.0,
                stats: Some(SummaryStats::from_samples(&[45.0, 46.0, 46.5, 47.0, 48.0])),
                status: GateStatus::Pass,
                notes: "5/5 runs sampled; PSS p50 41.2 MiB; settled 5000 ms (native hardware GPU)"
                    .to_owned(),
            },
            GateMeasurement {
                gate_id: GATE_IDLE_CPU_ID.to_owned(),
                title: "Idle CPU (Background)".to_owned(),
                workload: "5 runs, 2000 ms idle window after 5000 ms settle".to_owned(),
                unit: "%".to_owned(),
                budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
                budget_limit: 5.0,
                stats: Some(SummaryStats::from_samples(&[0.10, 0.12, 0.15, 0.18, 0.20])),
                status: GateStatus::Pass,
                notes: "5/5 runs sampled over 2000 ms idle window after 5000 ms settle (hardware target: < 1.0% / ~0%)".to_owned(),
            },
        ];

        let report = sample_report(
            sample_hardware("Ubuntu 24.04", "AMD Radeon RX (Vulkan); Wayland"),
            gates,
        );
        let md = format_ci_markdown(&report);

        assert_section4_table_has_five_columns(&md);
        let cold_row = section4_row(&md, "Cold start to first frame");
        assert!(cold_row.contains("**PASS** (native hardware GPU)"));
        assert!(cold_row.contains("110.20 ms"));
        assert!(cold_row.contains("SHALE_BENCH_READY_FILE"));
        assert!(!cold_row.to_ascii_lowercase().contains("not yet measured"));

        let rss_row = section4_row(&md, "Idle full process-tree RSS / PSS");
        assert!(rss_row.contains("**PASS** (native hardware GPU, empty window)"));
        assert!(rss_row.contains("RSS p50 46.50 MiB"));
        assert!(rss_row.contains("PSS p50 41.2 MiB"));
        assert!(!rss_row.to_ascii_lowercase().contains("not yet measured"));
        assert!(md.contains("PSS was captured on this host (PSS p50 41.2 MiB)"));
    }

    #[test]
    fn format_ci_markdown_preserves_unmeasured_status_when_app_gates_skipped() {
        let gates = vec![
            GateMeasurement {
                gate_id: GATE_COLD_START_ID.to_owned(),
                title: "Cold Start to First Frame".to_owned(),
                workload: "isolated `shale` launch to `SHALE_BENCH_READY_FILE`".to_owned(),
                unit: "ms".to_owned(),
                budget_label: "p50 < 150 ms".to_owned(),
                budget_limit: 150.0,
                stats: None,
                status: GateStatus::Skipped,
                notes: "not enabled; pass `--app-gates`".to_owned(),
            },
            GateMeasurement {
                gate_id: GATE_IDLE_RSS_ID.to_owned(),
                title: "Idle Memory RSS (Empty Window)".to_owned(),
                workload: "settled `shale` full process-tree VmRSS/PSS".to_owned(),
                unit: "MiB".to_owned(),
                budget_label: "p50 < 50 MiB".to_owned(),
                budget_limit: 50.0,
                stats: None,
                status: GateStatus::Skipped,
                notes: "not enabled; pass `--app-gates`".to_owned(),
            },
            GateMeasurement {
                gate_id: GATE_IDLE_CPU_ID.to_owned(),
                title: "Idle CPU (Background)".to_owned(),
                workload: "settled `shale` process-tree CPU% over idle window".to_owned(),
                unit: "%".to_owned(),
                budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
                budget_limit: 5.0,
                stats: None,
                status: GateStatus::Skipped,
                notes: "not enabled; pass `--app-gates`".to_owned(),
            },
        ];

        let report = sample_report(
            sample_hardware("Ubuntu 24.04", "Lavapipe Software Vulkan; X11 (:99)"),
            gates,
        );
        let md = format_ci_markdown(&report);

        assert_section4_table_has_five_columns(&md);
        assert!(
            md.contains(
                "## 1. Deterministic Headless CI Gates (Library & Storage Microbenchmarks)"
            )
        );
        assert!(md.contains("## 4. Unmeasured Full-GUI Desktop & Cross-Application Targets"));
        assert!(
            section4_row(&md, "Cold start to first frame")
                .contains("Not yet measured (`gate9a_cold_start_first_frame` skipped)")
        );
        assert!(
            section4_row(&md, "Idle full process-tree RSS / PSS")
                .contains("Not yet measured (`gate9b_idle_rss` skipped)")
        );
        assert!(
            section4_row(&md, "Idle CPU (background)")
                .contains("Not yet measured (`gate9c_idle_cpu` skipped)")
        );
    }

    #[test]
    fn format_ci_markdown_reports_failed_unmeasured_and_incomplete_app_gates() {
        // 1. All app gates failed without producing samples (e.g. startup timeout).
        let unmeasured_fail_gates = vec![
            GateMeasurement {
                gate_id: GATE_COLD_START_ID.to_owned(),
                title: "Cold Start to First Frame".to_owned(),
                workload: "2 isolated launches of `target/release/shale`".to_owned(),
                unit: "ms".to_owned(),
                budget_label: "p50 < 150 ms".to_owned(),
                budget_limit: 150.0,
                stats: None,
                status: GateStatus::Fail,
                notes: "2/2 runs missed SHALE_BENCH_READY_FILE within 15000 ms".to_owned(),
            },
            GateMeasurement {
                gate_id: GATE_IDLE_RSS_ID.to_owned(),
                title: "Idle Memory RSS (Empty Window)".to_owned(),
                workload: "2 runs, full process tree after 5000 ms settle".to_owned(),
                unit: "MiB".to_owned(),
                budget_label: "p50 < 50 MiB".to_owned(),
                budget_limit: 50.0,
                stats: None,
                status: GateStatus::Fail,
                notes: "incomplete idle RSS sampling (0/2 sampled; 2/2 runs missed SHALE_BENCH_READY_FILE)".to_owned(),
            },
            GateMeasurement {
                gate_id: GATE_IDLE_CPU_ID.to_owned(),
                title: "Idle CPU (Background)".to_owned(),
                workload: "2 runs, 2000 ms idle window after 5000 ms settle".to_owned(),
                unit: "%".to_owned(),
                budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
                budget_limit: 5.0,
                stats: None,
                status: GateStatus::Fail,
                notes: "incomplete idle CPU sampling (0/2 sampled; 2/2 runs missed SHALE_BENCH_READY_FILE)".to_owned(),
            },
        ];

        let report_unmeasured = sample_report(
            sample_hardware("macOS 26.6.2", "Apple M1 Max (Metal)"),
            unmeasured_fail_gates,
        );
        let md_unmeasured = format_ci_markdown(&report_unmeasured);
        assert_section4_table_has_five_columns(&md_unmeasured);
        assert!(md_unmeasured.contains("failed without verified measurements"));
        assert!(
            section4_row(&md_unmeasured, "Cold start to first frame")
                .contains("**FAIL** (unmeasured — 2/2 runs missed SHALE_BENCH_READY_FILE")
        );
        assert!(
            section4_row(&md_unmeasured, "Idle full process-tree RSS / PSS")
                .contains("PSS not yet measured")
        );

        // 2. Partial crash: Gate 9a passed, 9b & 9c recorded 1/2 samples and failed incomplete.
        let partial_gates = vec![
            GateMeasurement {
                gate_id: GATE_COLD_START_ID.to_owned(),
                title: "Cold Start to First Frame".to_owned(),
                workload: "2 isolated launches of `target/release/shale`".to_owned(),
                unit: "ms".to_owned(),
                budget_label: "p50 < 150 ms".to_owned(),
                budget_limit: 150.0,
                stats: Some(SummaryStats::from_samples(&[120.0, 130.0])),
                status: GateStatus::Pass,
                notes: "2/2 verified via SHALE_BENCH_READY_FILE (native hardware GPU)".to_owned(),
            },
            GateMeasurement {
                gate_id: GATE_IDLE_RSS_ID.to_owned(),
                title: "Idle Memory RSS (Empty Window)".to_owned(),
                workload: "2 runs, full process tree after 5000 ms settle".to_owned(),
                unit: "MiB".to_owned(),
                budget_label: "p50 < 50 MiB".to_owned(),
                budget_limit: 50.0,
                stats: Some(SummaryStats::single(48.0)),
                status: GateStatus::Fail,
                notes: "incomplete idle RSS sampling (1/2 runs survived settle window)".to_owned(),
            },
            GateMeasurement {
                gate_id: GATE_IDLE_CPU_ID.to_owned(),
                title: "Idle CPU (Background)".to_owned(),
                workload: "2 runs, 2000 ms idle window after 5000 ms settle".to_owned(),
                unit: "%".to_owned(),
                budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
                budget_limit: 5.0,
                stats: Some(SummaryStats::single(0.3)),
                status: GateStatus::Fail,
                notes: "incomplete idle CPU sampling (1/2 runs survived idle CPU window)"
                    .to_owned(),
            },
        ];

        let report_partial = sample_report(
            sample_hardware("macOS 26.6.2", "Apple M1 Max (Metal)"),
            partial_gates,
        );
        let md_partial = format_ci_markdown(&report_partial);
        assert_section4_table_has_five_columns(&md_partial);
        assert!(
            section4_row(&md_partial, "Cold start to first frame")
                .contains("**PASS** (native hardware GPU)")
        );
        assert!(
            section4_row(&md_partial, "Idle full process-tree RSS / PSS")
                .contains("**FAIL** (incomplete —")
        );
        assert!(
            section4_row(&md_partial, "Idle CPU (background)").contains("**FAIL** (incomplete —")
        );
        // Incomplete notes omit PSS even when it was sampled, so the host must not be blamed.
        assert!(!md_partial.contains("unavailable on host"));
        assert!(!md_partial.contains("PSS was unavailable"));
        assert!(md_partial.contains(
            "PSS remains **not yet measured** (not reported because idle RSS sampling was incomplete)"
        ));
    }

    #[test]
    fn format_ci_markdown_does_not_claim_launches_when_required_app_gates_never_started() {
        let reason = "release binary not found; build `cargo build --release -p shale-app` or pass `--binary <path>`";
        let gates = [
            (GATE_COLD_START_ID, "ms"),
            (GATE_IDLE_RSS_ID, "MiB"),
            (GATE_IDLE_CPU_ID, "%"),
        ]
        .into_iter()
        .map(|(gate_id, unit)| GateMeasurement {
            gate_id: gate_id.to_owned(),
            title: gate_id.to_owned(),
            workload: "app runtime gate".to_owned(),
            unit: unit.to_owned(),
            budget_label: "budget".to_owned(),
            budget_limit: 1.0,
            stats: None,
            status: GateStatus::Fail,
            notes: reason.to_owned(),
        })
        .collect();
        let md = format_ci_markdown(&sample_report(
            sample_hardware("macOS 26.6.2", "Apple M1 Max (Metal)"),
            gates,
        ));

        assert_section4_table_has_five_columns(&md);
        assert!(!md.to_ascii_lowercase().contains("attempted"));
        assert!(!md.contains("using isolated blank profiles"));
        assert!(md.contains("enabled but **failed without verified measurements**"));
        let cold_row = section4_row(&md, "Cold start to first frame");
        assert!(cold_row.contains("**FAIL** (unmeasured — release binary not found"));
        assert!(!cold_row.contains("SHALE_BENCH_READY_FILE"));
    }

    #[test]
    fn format_ci_markdown_separates_idle_cpu_ci_pass_from_missed_desktop_target() {
        // (samples, desktop target met): between the limits, median-only below, fully below.
        for (samples, desktop_met) in [
            ([1.5, 1.5, 3.0], false),
            ([0.5, 0.5, 3.0], false),
            ([0.2, 0.3, 0.4], true),
        ] {
            let stats = SummaryStats::from_samples(&samples);
            let gate = GateMeasurement {
                gate_id: GATE_IDLE_CPU_ID.to_owned(),
                title: "Idle CPU (Background)".to_owned(),
                workload: "3 runs".to_owned(),
                unit: "%".to_owned(),
                budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
                budget_limit: 5.0,
                stats: Some(stats),
                status: GateMeasurement::evaluate_p50_and_p95(stats.p50, 2.0, stats.p95, 5.0),
                notes: "3/3 runs sampled (hardware target: < 1.0% / ~0%)".to_owned(),
            };
            assert_eq!(gate.status, GateStatus::Pass);
            let md = format_ci_markdown(&sample_report(
                sample_hardware("macOS 26.6.2", "Apple M1 Max (Metal)"),
                vec![gate],
            ));
            assert_section4_table_has_five_columns(&md);
            let row = section4_row(&md, "Idle CPU (background)");
            assert!(row.contains("against CI budget `p50 < 2.0% & p95 < 5.0%`"));
            let verdict = if desktop_met { "met" } else { "**not met**" };
            assert!(
                row.contains(&format!("desktop target `< 1.0%`: {verdict} (p95")),
                "{row}"
            );
        }
    }

    #[test]
    fn format_ci_markdown_distinguishes_software_rasterizer_app_gates_from_hardware_gpu() {
        let gates = vec![
            GateMeasurement {
                gate_id: GATE_COLD_START_ID.to_owned(),
                title: "Cold Start to First Frame".to_owned(),
                workload: "5 isolated launches of `target/release/shale`".to_owned(),
                unit: "ms".to_owned(),
                budget_label: "p50 < 2000 ms".to_owned(),
                budget_limit: 2000.0,
                stats: Some(SummaryStats::from_samples(&[
                    580.0, 600.0, 616.74, 650.0, 740.64,
                ])),
                status: GateStatus::Pass,
                notes: "5/5 verified via SHALE_BENCH_READY_FILE (Xvfb/Lavapipe software Vulkan CI ceiling; hardware desktop target: p50 < 150 ms)".to_owned(),
            },
            GateMeasurement {
                gate_id: GATE_IDLE_RSS_ID.to_owned(),
                title: "Idle Memory RSS (Empty Window)".to_owned(),
                workload: "5 runs, full process tree after 5000 ms settle".to_owned(),
                unit: "MiB".to_owned(),
                budget_label: "p50 < 250 MiB".to_owned(),
                budget_limit: 250.0,
                stats: Some(SummaryStats::from_samples(&[
                    174.1, 174.5, 174.7, 174.8, 174.83,
                ])),
                status: GateStatus::Pass,
                notes: "5/5 runs sampled; PSS p50 153.9 MiB; settled 5000 ms (Xvfb/Lavapipe software Vulkan CI ceiling includes Mesa/LLVM software-GPU pages; hardware desktop target: p50 < 50 MiB)".to_owned(),
            },
            GateMeasurement {
                gate_id: GATE_IDLE_CPU_ID.to_owned(),
                title: "Idle CPU (Background)".to_owned(),
                workload: "5 runs, 2000 ms idle window after 5000 ms settle".to_owned(),
                unit: "%".to_owned(),
                budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
                budget_limit: 5.0,
                stats: Some(SummaryStats::from_samples(&[0.2, 0.3, 0.4, 0.5, 0.6])),
                status: GateStatus::Pass,
                notes: "5/5 runs sampled over 2000 ms idle window after 5000 ms settle (hardware target: < 1.0% / ~0%)".to_owned(),
            },
        ];

        let report = sample_report(
            sample_hardware("Ubuntu 24.04", "Lavapipe Software Vulkan; X11 (:99)"),
            gates,
        );
        let md = format_ci_markdown(&report);

        assert_section4_table_has_five_columns(&md);
        let cold_row = section4_row(&md, "Cold start to first frame");
        assert!(
            cold_row.contains(
                "**PASS** (software rasterizer CI ceiling; hardware GPU not yet measured)"
            )
        );
        assert!(cold_row.contains("616.74 ms"));

        let rss_row = section4_row(&md, "Idle full process-tree RSS / PSS");
        assert!(rss_row.contains(
            "**PASS** (software rasterizer CI ceiling, empty window; hardware GPU not yet measured)"
        ));
        assert!(rss_row.contains("PSS p50 153.9 MiB"));

        let cpu_row = section4_row(&md, "Idle CPU (background)");
        assert!(cpu_row.contains("**PASS** (software rasterizer CI) against CI budget"));
        assert!(cpu_row.contains("desktop target `< 1.0%`: not yet measured on hardware GPU"));
    }
}
