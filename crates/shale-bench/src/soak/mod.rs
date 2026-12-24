//! Long-running memory & SQLite WAL stability soak benchmark (`shale-bench soak`).
//!
//! Drives sustained, realistic desktop workloads against the built-in mock SSE
//! server, `shale-providers`, `shale-core`, `shale-store`, and `shale-ui` state
//! caches to catch slow memory leaks, detached Tokio tasks, dropped channel
//! receivers, unbounded UI caches, and uncheckpointed SQLite WAL growth:
//!
//! 1. Sustained mock SSE streaming completions AND mid-stream cancellations via
//!    [`OpenAiProvider`] + [`coalesce_stream`] + [`CancellationToken`]
//! 2. Repeated conversation switching, branch creation/switching
//!    ([`ConversationTree::switch_sibling`]), and 4-column Arena runs (including
//!    periodic mid-stream 4-way Arena cancellations)
//! 3. Periodic local RAG hybrid queries, incremental document re-indexing,
//!    FTS5 message search, and SQLite WAL checkpointing & file-size sampling

mod evaluate;
mod report;
mod run;
#[cfg(test)]
mod tests;
mod workloads;

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use shale_core::{ProviderConfig, ProviderId, ProviderKind};
use shale_providers::{LlmProvider, OpenAiProvider};

use crate::budgets::{
    DEFAULT_SOAK_MAX_RSS_GROWTH_MIB, DEFAULT_SOAK_MAX_RSS_GROWTH_PCT, DEFAULT_SOAK_MAX_WAL_MIB,
};
use crate::hardware::HardwareInfo;
use crate::mock_server::{MockServerConfig, spawn_mock_server};
use crate::seed::DEFAULT_SEED;

pub(crate) use evaluate::bytes_to_mib;
pub use evaluate::linear_regression_slope;
pub use report::{format_soak_json, format_soak_markdown};
use run::run_soak_with_provider;

/// Default total cycles for `shale-bench soak`.
pub const DEFAULT_SOAK_CYCLES: usize = 500;

/// Default warmup cycle index where baseline RSS is anchored.
pub const DEFAULT_SOAK_WARMUP: usize = 50;

pub(crate) const MIB: f64 = 1_024.0 * 1_024.0;

/// Configuration for [`run_soak_benchmark`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoakConfig {
    /// Deterministic PRNG seed controlling corpus, mock streams, and query rotation.
    pub seed: u64,
    /// Total soak cycles to execute (including warmup cycles). Default: `500`.
    pub cycles: usize,
    /// Warmup cycle index (`1..cycles`) at which baseline RSS is anchored. Default: `50`.
    pub warmup_cycles: usize,
    /// Maximum allowed post-warmup RSS growth in MiB (`final_rss - warmup_rss`). Default: `15.0`.
    pub max_rss_growth_mib: f64,
    /// Maximum allowed post-warmup RSS growth percentage relative to warmup RSS. Default: `15.0`.
    pub max_rss_growth_pct: f64,
    /// Maximum allowed SQLite `-wal` file size in MiB across the soak run. Default: `16.0`.
    pub max_wal_mib: f64,
    /// Sample RSS/WAL trajectory every N cycles (warmup and final cycles are always sampled).
    pub sample_interval: usize,
    /// Run a 4-column Arena session every N cycles. Default: `5`.
    pub arena_interval: usize,
    /// Run a local RAG hybrid query (+ periodic incremental re-index) every N cycles. Default: `5`.
    pub rag_interval: usize,
    /// Run `PRAGMA wal_checkpoint(TRUNCATE)` every N cycles (plus warmup & final). Default: `20`.
    pub checkpoint_interval: usize,
    /// Execute a mid-stream SSE cancellation every N cycles. Default: `3`.
    pub cancel_interval: usize,
    /// Rolling pool size of active conversations kept in SQLite to hold steady-state DB footprint.
    pub active_conversation_pool: usize,
    /// Local knowledge documents seeded into the soak RAG folder. Default: `40`.
    pub knowledge_docs: usize,
    /// Tokens emitted per mock SSE completion. Default: `48`.
    pub tokens_per_stream: usize,
    /// Mock SSE token emission rate (tokens/sec). Default: `4000.0`.
    pub mock_tps: f64,
    /// Mock SSE time-to-first-token in milliseconds. Default: `2`.
    pub mock_ttft_ms: u64,
}

impl Default for SoakConfig {
    fn default() -> Self {
        Self {
            seed: DEFAULT_SEED,
            cycles: DEFAULT_SOAK_CYCLES,
            warmup_cycles: DEFAULT_SOAK_WARMUP,
            max_rss_growth_mib: DEFAULT_SOAK_MAX_RSS_GROWTH_MIB,
            max_rss_growth_pct: DEFAULT_SOAK_MAX_RSS_GROWTH_PCT,
            max_wal_mib: DEFAULT_SOAK_MAX_WAL_MIB,
            sample_interval: 10,
            arena_interval: 5,
            rag_interval: 5,
            checkpoint_interval: 20,
            cancel_interval: 3,
            active_conversation_pool: 16,
            knowledge_docs: 40,
            tokens_per_stream: 48,
            mock_tps: 4_000.0,
            mock_ttft_ms: 2,
        }
    }
}

impl SoakConfig {
    /// Builds a fast CI-safe smoke configuration (e.g., 30–50 cycles) that
    /// exercises every soak subsystem within a few seconds.
    #[must_use]
    pub fn smoke(cycles: usize, warmup_cycles: usize) -> Self {
        let cycles = cycles.max(10);
        let warmup = warmup_cycles.clamp(2, cycles - 1);
        Self {
            cycles,
            warmup_cycles: warmup,
            sample_interval: (cycles / 10).clamp(1, 10),
            checkpoint_interval: (cycles / 4).clamp(5, 20),
            knowledge_docs: 24,
            tokens_per_stream: 36,
            ..Self::default()
        }
    }

    /// Validates configuration invariants prior to running the soak benchmark.
    pub fn validate(&self) -> Result<()> {
        if self.cycles < 2 {
            bail!("soak `--cycles` must be at least 2, got {}", self.cycles);
        }
        if self.warmup_cycles == 0 || self.warmup_cycles >= self.cycles {
            bail!(
                "soak `--warmup` ({}) must be in 1..cycles (cycles={})",
                self.warmup_cycles,
                self.cycles
            );
        }
        if !self.max_rss_growth_mib.is_finite() || self.max_rss_growth_mib <= 0.0 {
            bail!(
                "soak `--max-rss-growth-mib` must be positive and finite, got {}",
                self.max_rss_growth_mib
            );
        }
        if !self.max_rss_growth_pct.is_finite() || self.max_rss_growth_pct <= 0.0 {
            bail!(
                "soak `--max-rss-growth-pct` must be positive and finite, got {}",
                self.max_rss_growth_pct
            );
        }
        if !self.max_wal_mib.is_finite() || self.max_wal_mib <= 0.0 {
            bail!(
                "soak `--max-wal-mib` must be positive and finite, got {}",
                self.max_wal_mib
            );
        }
        Ok(())
    }
}

/// Single trajectory snapshot sampled at a cycle boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SoakSample {
    /// Cycle number (`0` = initial post-seed baseline, `warmup_cycles` = warmup anchor, `cycles` = final).
    pub cycle: usize,
    /// Elapsed wall-clock milliseconds since soak start.
    pub elapsed_ms: f64,
    /// Current process resident set size (RSS) in bytes.
    pub rss_bytes: u64,
    /// Current process RSS in MiB.
    pub rss_mib: f64,
    /// Optional Linux proportional set size (PSS) in KiB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pss_kb: Option<u64>,
    /// Main SQLite database file size in bytes.
    pub db_bytes: u64,
    /// SQLite `-wal` sidecar file size in bytes right after sampling/checkpoint.
    pub wal_bytes: u64,
    /// Peak SQLite `-wal` sidecar file size observed since the previous sample (before checkpoint).
    pub peak_wal_since_prev_bytes: u64,
    /// Number of conversations currently stored in SQLite.
    pub stored_conversations: usize,
    /// Number of messages currently stored in SQLite.
    pub stored_messages: u64,
    /// Number of cached per-message citations currently held in [`ShaleUiState`].
    pub ui_citations_cached: usize,
    /// Whether this sample represents the warmup anchor point.
    pub is_warmup_anchor: bool,
}

/// Aggregate workload counters recorded during a soak run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoakWorkloadStats {
    pub completed_streams: usize,
    pub cancelled_streams: usize,
    /// Number of required cancellation streams or Arena columns that did not
    /// terminate as cancelled (e.g. finished normally or truncated).
    pub missed_cancellations: usize,
    pub total_tokens_streamed: usize,
    pub dropped_tokens: usize,
    pub total_coalesced_flushes: usize,
    pub total_markdown_blocks_parsed: usize,
    pub conversation_switches: usize,
    pub branch_creations: usize,
    pub branch_switches: usize,
    pub conversations_rotated: usize,
    pub arena_runs: usize,
    pub arena_cancellations: usize,
    pub rag_queries: usize,
    pub rag_queries_with_hits: usize,
    pub rag_reindexes: usize,
    pub fts_queries: usize,
    pub wal_checkpoints: usize,
    pub wal_checkpoint_busy_count: usize,
    pub mock_requests_served: u64,
}

/// Budget pass/fail evaluation for a [`SoakReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SoakBudgetEvaluation {
    /// Post-warmup RSS delta (`final_rss - warmup_rss`) is `<= max_rss_growth_mib`.
    pub rss_growth_within_mib_budget: bool,
    /// Post-warmup RSS delta percentage is `<= max_rss_growth_pct`.
    pub rss_growth_within_pct_budget: bool,
    /// Post-warmup RSS passes when within both the absolute MiB ceiling and percentage ceiling.
    pub rss_within_budget: bool,
    /// Peak and final SQLite WAL sizes stayed `<= max_wal_mib`.
    pub wal_within_budget: bool,
    /// Completed streams and Arena runs delivered every expected token with zero drops.
    pub zero_dropped_tokens: bool,
    /// Every required mid-stream cancellation (single-stream and Arena) terminated as cancelled.
    pub cancellations_honored: bool,
    /// UI state caches (including `message_citations`) stayed strictly bounded.
    pub caches_bounded: bool,
    /// Overall soak pass/fail verdict.
    pub passed: bool,
    /// Human-readable reasons for any failed checks.
    pub failure_reasons: Vec<String>,
}

/// Complete JSON-serializable report returned by [`run_soak_benchmark`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoakReport {
    pub hardware: HardwareInfo,
    pub config: SoakConfig,
    pub elapsed_ms: f64,
    pub warmup_rss_bytes: u64,
    pub warmup_rss_mib: f64,
    pub final_rss_bytes: u64,
    pub final_rss_mib: f64,
    pub peak_post_warmup_rss_bytes: u64,
    pub peak_post_warmup_rss_mib: f64,
    pub rss_growth_bytes: i64,
    pub rss_growth_mib: f64,
    pub rss_growth_pct: f64,
    /// Linear-regression RSS slope (MiB per 100 cycles) across all post-warmup samples.
    pub rss_slope_mib_per_100_cycles: f64,
    pub peak_wal_bytes: u64,
    pub peak_wal_mib: f64,
    pub final_wal_bytes: u64,
    pub final_wal_mib: f64,
    pub final_db_bytes: u64,
    pub final_db_mib: f64,
    pub final_ui_citations_cached: usize,
    pub workload: SoakWorkloadStats,
    pub evaluation: SoakBudgetEvaluation,
    pub trajectory: Vec<SoakSample>,
}

/// Runs the reproducible multi-subsystem soak benchmark against the built-in
/// mock SSE server, file-backed SQLite WAL+FTS5 store, local RAG knowledge
/// index, and [`ShaleUiState`].
pub async fn run_soak_benchmark(config: &SoakConfig) -> Result<SoakReport> {
    config.validate()?;

    // Spawn built-in mock SSE server and build a single reusable OpenAiProvider client pool.
    let mock_cfg = MockServerConfig {
        bind_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        tokens_per_sec: config.mock_tps.max(100.0),
        ttft_ms: config.mock_ttft_ms,
        tokens_per_response: config.tokens_per_stream.max(8),
        seed: config.seed,
        burst_size: 3,
        jitter_ratio: 0.25,
        emit_reasoning: true,
        emit_tool_calls: false,
        fault_injection: crate::mock_server::MockFaultInjection::None,
    };
    let server = spawn_mock_server(mock_cfg).await?;
    let provider_cfg = ProviderConfig {
        id: ProviderId::new(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: "Shale Soak Mock".to_owned(),
        base_url: server.base_url_v1(),
        enabled: true,
        keychain_account: String::new(),
    };
    let provider: Arc<dyn LlmProvider> = Arc::new(
        OpenAiProvider::new(&provider_cfg, None)
            .context("failed to construct OpenAiProvider for soak benchmark")?,
    );

    let report_res = run_soak_with_provider(config, provider, Some(&server)).await;
    server.shutdown().await;
    report_res
}
