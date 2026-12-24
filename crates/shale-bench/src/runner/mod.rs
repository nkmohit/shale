//! Deterministic CI benchmark runner, budget verification, and `BENCHMARKS.md` / CSV reporting.

mod binary;
mod report;
#[cfg(test)]
mod tests;
mod workloads;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use shale_core::ConversationTree;

use crate::budgets::{CiBudgets, DesktopBudgets, GateMeasurement, LatencyBucket};
use crate::hardware::{HardwareInfo, read_self_pss_kb, read_self_rss_kb};
use crate::html_export::bench_html_export;
use crate::knowledge::{
    DEFAULT_KNOWLEDGE_DOC_COUNT, DEFAULT_KNOWLEDGE_TOP_K, KnowledgeBenchConfig,
    KnowledgeBenchDetail, run_knowledge_gate,
};
use crate::mock_server::ArenaThroughputReport;
use crate::seed::{DEFAULT_SEED, open_shale_store};
use crate::ui_gates::{bench_app_runtime_gates, bench_headless_ui_gates};

use binary::bench_release_binary_size;
pub(crate) use binary::resolve_release_binary_path;
pub use binary::{release_binary_candidates, resolve_bench_binary};
pub use report::{format_ci_csv, format_ci_markdown};
use workloads::{bench_arena_parallel_sse, bench_working_set_rss};
pub(crate) use workloads::{bench_conversation_tree, bench_sqlite_fts5};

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
