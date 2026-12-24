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

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use shale_core::markdown::{split_frozen_and_tail, split_markdown_blocks};
use shale_core::{
    ArenaColumn, ArenaSession, ArenaSessionId, Conversation, ConversationId, ConversationTree,
    CoreEvent, KnowledgeCitation, Message, MessageStatus, ModelParams, ProviderConfig, ProviderId,
    ProviderKind, ResponseLatency, TokenUsage,
};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, LlmProvider, OpenAiProvider, PartStream,
    ProviderError, StreamPart, coalesce_stream,
};
use shale_store::secrets::checkpoint_store_wal;
use shale_store::{MemorySecretStore, Store};
use shale_ui::ShaleUiState;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use crate::budgets::{
    DEFAULT_SOAK_MAX_RSS_GROWTH_MIB, DEFAULT_SOAK_MAX_RSS_GROWTH_PCT, DEFAULT_SOAK_MAX_WAL_MIB,
    SOAK_MAX_UI_CITATIONS,
};
use crate::hardware::{HardwareInfo, current_process_rss_bytes, read_self_pss_kb};
use crate::knowledge::{DEFAULT_KNOWLEDGE_BENCH_QUERIES, generate_knowledge_corpus};
use crate::mock_server::{
    MOCK_ARENA_MODELS, MockServerConfig, MockServerHandle, expected_response_tokens,
    spawn_mock_server,
};
use crate::seed::{DEFAULT_FTS5_BENCH_QUERIES, DEFAULT_SEED, DeterministicRng};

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

async fn run_soak_with_provider(
    config: &SoakConfig,
    provider: Arc<dyn LlmProvider>,
    mock_server: Option<&MockServerHandle>,
) -> Result<SoakReport> {
    config.validate()?;

    let hardware = HardwareInfo::detect();
    let run_start = Instant::now();
    let mut rng = DeterministicRng::new(config.seed ^ 0x50A4_C0DE_0304);

    let temp_dir = TempDir::new().context("failed to create temp directory for soak benchmark")?;
    let db_path = temp_dir.path().join("shale_soak.sqlite");
    let wal_path = sidecar_path(&db_path, "-wal");
    let kb_dir = temp_dir.path().join("knowledge");

    let secrets = Arc::new(MemorySecretStore::new());
    let store =
        Arc::new(Store::open(&db_path, secrets).with_context(|| {
            format!("failed to open soak SQLite store at {}", db_path.display())
        })?);

    // 1. Seed deterministic local knowledge corpus for periodic RAG queries & incremental re-indexing.
    let _corpus_summary = generate_knowledge_corpus(&kb_dir, config.seed, config.knowledge_docs)?;
    let rotating_doc_path = kb_dir.join("soak_rotating_attachment.md");
    fs::write(
        &rotating_doc_path,
        "# Rotating Soak Attachment\n\nInitial WAL checkpoint and memory stability baseline.\n",
    )
    .context("failed to seed rotating soak attachment document")?;
    let kb_folder = store
        .add_knowledge_folder("soak-knowledge", &kb_dir)
        .context("failed to register soak knowledge folder")?;
    let _initial_index = store
        .index_knowledge_folder(&kb_folder.id)
        .context("failed to index soak knowledge folder")?;

    // 2. Seed an initial rolling pool of conversations with existing branches.
    let pool_size = config.active_conversation_pool.max(4);
    let mut conv_pool: VecDeque<ConversationId> = VecDeque::with_capacity(pool_size + 2);
    for idx in 0..pool_size {
        let conv_id = create_seeded_branching_conversation(&store, idx)?;
        conv_pool.push_back(conv_id);
    }
    let mut arena_pool: VecDeque<ArenaSessionId> = VecDeque::with_capacity(16);

    let mut ui_state = ShaleUiState::default();
    let initial_summaries = store.list_conversations()?;
    ui_state.apply_core_event(CoreEvent::ConversationsLoaded {
        conversations: initial_summaries,
        folders: Vec::new(),
    });

    // Initial WAL checkpoint before cycle 0 baseline sample.
    let _ = checkpoint_store_wal(&store)?;
    let mut workload = SoakWorkloadStats {
        wal_checkpoints: 1,
        ..SoakWorkloadStats::default()
    };

    let sample_interval = config.sample_interval.max(1);
    let arena_interval = config.arena_interval.max(1);
    let rag_interval = config.rag_interval.max(1);
    let checkpoint_interval = config.checkpoint_interval.max(1);
    let cancel_interval = config.cancel_interval.max(2);
    let coalesce_window = Duration::from_millis(4);

    let mut trajectory = Vec::with_capacity((config.cycles / sample_interval) + 4);
    let mut peak_wal_bytes = optional_file_len(&wal_path)?;
    let mut window_peak_wal_bytes = peak_wal_bytes;

    trajectory.push(capture_sample(
        0,
        run_start.elapsed(),
        &db_path,
        &wal_path,
        &store,
        &ui_state,
        window_peak_wal_bytes,
        false,
    )?);
    window_peak_wal_bytes = 0;

    let mut warmup_rss_bytes: Option<u64> = None;
    let mut peak_post_warmup_rss_bytes: u64 = 0;

    // 3. Main soak loop.
    for cycle in 1..=config.cycles {
        // A. Conversation switching + UI cache exercise.
        let conv_idx = (cycle - 1) % conv_pool.len();
        let conv_id = conv_pool[conv_idx];
        let mut tree = store
            .load_tree(conv_id)
            .with_context(|| format!("soak cycle {cycle}: failed to load tree {conv_id}"))?;
        ui_state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree.clone()),
        });
        let _ = ui_state.sidebar_display_rows();
        let _ = ui_state.cached_branch_map();
        let _ = ui_state.active_path_node(0);
        let _ = ui_state.active_path_usage_and_cost();
        workload.conversation_switches += 1;

        // B. Branch creation (alternating trunk continuation vs sibling fork).
        let active_path = tree
            .conversation()
            .active_leaf
            .map(|leaf| tree.active_path(leaf))
            .unwrap_or_default();
        let create_sibling_branch = cycle % 2 == 0 && active_path.len() >= 2;
        let user_parent = if create_sibling_branch {
            // Branch off an existing parent node to create a sibling fork.
            let pivot_pos = active_path.len().saturating_sub(2);
            active_path[pivot_pos].parent_id
        } else {
            tree.conversation().active_leaf
        };

        let user_msg = Message::user(
            conv_id,
            user_parent,
            format!(
                "Soak cycle {cycle}: analyze SQLite WAL checkpointing and SSE cancellation safety (seed={}).",
                rng.next_u64() & 0xFFFF
            ),
        );
        let user_id = user_msg.id;
        store.insert_message(&user_msg)?;
        tree.insert_message(user_msg.clone())?;
        ui_state.apply_core_event(CoreEvent::MessageAdded {
            conversation_id: conv_id,
            message: Box::new(user_msg),
        });
        if create_sibling_branch {
            workload.branch_creations += 1;
        }

        let model_id = MOCK_ARENA_MODELS[cycle % MOCK_ARENA_MODELS.len()].0;
        let mut assistant_msg = Message::assistant(
            conv_id,
            Some(user_id),
            ProviderKind::OpenAiCompatible,
            model_id,
            "",
            MessageStatus::Streaming,
        );
        let assistant_id = assistant_msg.id;
        store.insert_message(&assistant_msg)?;
        tree.insert_message(assistant_msg.clone())?;
        ui_state.apply_core_event(CoreEvent::MessageAdded {
            conversation_id: conv_id,
            message: Box::new(assistant_msg.clone()),
        });

        // C. Mock SSE completion OR mid-stream cancellation.
        let is_cancel_cycle = cycle % cancel_interval == 0;
        let stream_coalesce_window = if is_cancel_cycle {
            // Flush the first delta immediately on cancellation cycles so cancellation
            // always fires mid-stream without racing a coalescing timer against short streams.
            Duration::ZERO
        } else {
            coalesce_window
        };
        let stream_outcome = run_single_soak_stream(
            Arc::clone(&provider),
            conv_id,
            assistant_id,
            model_id,
            config.tokens_per_stream,
            stream_coalesce_window,
            is_cancel_cycle,
            &mut ui_state,
        )
        .await
        .with_context(|| format!("soak cycle {cycle}: SSE stream failed"))?;

        workload.total_tokens_streamed += stream_outcome.raw_tokens;
        workload.total_coalesced_flushes += stream_outcome.coalesced_flushes;
        workload.total_markdown_blocks_parsed += stream_outcome.markdown_blocks_parsed;

        assistant_msg.content = stream_outcome.content;
        assistant_msg.reasoning = stream_outcome.reasoning;
        match stream_outcome.terminal_outcome {
            ObservedStreamOutcome::Cancelled => {
                workload.cancelled_streams += 1;
                assistant_msg.status = MessageStatus::Cancelled;
            }
            ObservedStreamOutcome::Completed => {
                workload.completed_streams += 1;
                assistant_msg.status = MessageStatus::Complete;
                assistant_msg.usage = stream_outcome.usage;
                assistant_msg.latency = stream_outcome.latency;
                if is_cancel_cycle {
                    // Required cancellation cycle completed normally instead of cancelling.
                    workload.missed_cancellations += 1;
                } else {
                    let expected_text: String =
                        expected_response_tokens(model_id, config.tokens_per_stream, config.seed)
                            .concat();
                    if stream_outcome.raw_tokens < config.tokens_per_stream {
                        workload.dropped_tokens +=
                            config.tokens_per_stream - stream_outcome.raw_tokens;
                    }
                    if assistant_msg.content != expected_text {
                        workload.dropped_tokens += 1;
                    }
                }
            }
            ObservedStreamOutcome::Truncated => {
                assistant_msg.status = MessageStatus::Error(
                    "soak stream ended without Finished or Cancelled terminal event".to_owned(),
                );
                if is_cancel_cycle {
                    workload.missed_cancellations += 1;
                } else {
                    workload.dropped_tokens += 1;
                }
            }
        }

        store.update_message_content(
            assistant_id,
            &assistant_msg.content,
            assistant_msg.reasoning.as_deref(),
        )?;
        store.update_message_status(assistant_id, &assistant_msg.status)?;
        store.set_active_leaf(conv_id, Some(assistant_id))?;
        ui_state.apply_core_event(CoreEvent::StreamFinished {
            conversation_id: conv_id,
            message_id: assistant_id,
            usage: assistant_msg.usage,
            latency: assistant_msg.latency,
            pricing: assistant_msg.pricing,
            status: assistant_msg.status.clone(),
        });

        // Exercise sibling branch switching if the newly created node has siblings.
        let (sib_idx, sib_total, _) = tree.siblings(user_id);
        if sib_total > 1 {
            let delta = if sib_idx + 1 < sib_total { 1 } else { -1 };
            let switched_leaf = tree.switch_sibling(user_id, delta)?;
            store.set_active_leaf(conv_id, Some(switched_leaf))?;
            ui_state.apply_core_event(CoreEvent::ConversationUpdated {
                conversation: tree.conversation().clone(),
            });
            let _ = ui_state.cached_branch_map();
            workload.branch_switches += 1;
        }

        // D. Periodic 4-column Arena run (including periodic 4-way mid-stream cancellation).
        if cycle % arena_interval == 0 {
            let arena_run_idx = cycle / arena_interval;
            let cancel_arena = arena_run_idx.is_multiple_of(4);
            let arena_coalesce_window = if cancel_arena {
                Duration::ZERO
            } else {
                coalesce_window
            };
            let arena_outcome = run_arena_soak_session(
                Arc::clone(&provider),
                config.tokens_per_stream,
                arena_coalesce_window,
                config.seed,
                cancel_arena,
                &mut ui_state,
            )
            .await
            .with_context(|| format!("soak cycle {cycle}: 4-column Arena run failed"))?;

            workload.total_tokens_streamed += arena_outcome.total_raw_tokens;
            workload.total_coalesced_flushes += arena_outcome.total_flushes;
            workload.total_markdown_blocks_parsed += arena_outcome.total_markdown_blocks;
            workload.dropped_tokens += arena_outcome.dropped_tokens;
            workload.missed_cancellations += arena_outcome.missed_cancellations;

            if cancel_arena {
                if arena_outcome.cancelled_columns == MOCK_ARENA_MODELS.len()
                    && arena_outcome.missed_cancellations == 0
                {
                    workload.arena_cancellations += 1;
                }
            } else {
                if arena_outcome.completed_columns == MOCK_ARENA_MODELS.len() {
                    workload.arena_runs += 1;
                }
                store.save_arena_session(&arena_outcome.session)?;
                arena_pool.push_back(arena_outcome.session.id);
                // Keep a rolling window of stored Arena sessions so DB size stays steady-state.
                while arena_pool.len() > 8 {
                    if let Some(old_arena_id) = arena_pool.pop_front() {
                        let _ = store.delete_arena_session(old_arena_id)?;
                    }
                }
            }
        }

        // E. Periodic local RAG query, incremental attachment re-index, citation UI event & FTS5 query.
        if cycle % rag_interval == 0 {
            let q_idx = (cycle / rag_interval) % DEFAULT_KNOWLEDGE_BENCH_QUERIES.len();
            let rag_query = DEFAULT_KNOWLEDGE_BENCH_QUERIES[q_idx];
            let res = store
                .query_knowledge(None, rag_query, 6)
                .with_context(|| format!("soak cycle {cycle}: query_knowledge failed"))?;
            workload.rag_queries += 1;
            if !res.passages.is_empty() {
                workload.rag_queries_with_hits += 1;
            }
            let citations: Vec<KnowledgeCitation> = res
                .passages
                .into_iter()
                .map(|p| KnowledgeCitation {
                    citation_index: p.citation_index,
                    folder_id: p.folder_id,
                    folder_name: kb_folder.name.clone(),
                    relative_path: p.relative_path,
                    start_line: p.start_line,
                    end_line: p.end_line,
                    excerpt: p.excerpt,
                    score: p.score,
                    file_hash: Some(p.content_hash),
                    ..KnowledgeCitation::default()
                })
                .collect();
            ui_state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: conv_id,
                message_id: assistant_id,
                citations,
            });

            // Every other RAG cycle, update the rotating attachment file and re-index incrementally.
            if (cycle / rag_interval).is_multiple_of(2) {
                let doc_body = format!(
                    "# Rotating Soak Attachment (cycle {cycle})\n\n\
                     SQLite WAL checkpoint verification and FTS5 porter unicode61 hybrid search \
                     metrics recorded at cycle {cycle} with deterministic token stream verification.\n"
                );
                fs::write(&rotating_doc_path, doc_body)
                    .context("failed updating rotating soak attachment")?;
                let _stats = store.index_knowledge_folder(&kb_folder.id)?;
                workload.rag_reindexes += 1;
            }

            let fts_query = DEFAULT_FTS5_BENCH_QUERIES
                [(cycle / rag_interval) % DEFAULT_FTS5_BENCH_QUERIES.len()];
            let (hits, _) = store.search_messages(fts_query, 20)?;
            std::hint::black_box(hits.len());
            workload.fts_queries += 1;
        }

        // F. Rolling conversation rotation so SQLite reuses freed pages rather than growing unboundedly.
        if cycle % 4 == 0 {
            let fresh_id = create_seeded_branching_conversation(&store, pool_size + cycle)?;
            conv_pool.push_back(fresh_id);
            if conv_pool.len() > pool_size
                && let Some(evicted_id) = conv_pool.pop_front()
            {
                let _ = store.delete_conversation(evicted_id)?;
                ui_state.apply_core_event(CoreEvent::ConversationDeleted {
                    conversation_id: evicted_id,
                });
                workload.conversations_rotated += 1;
            }
            let summaries = store.list_conversations()?;
            ui_state.apply_core_event(CoreEvent::ConversationsLoaded {
                conversations: summaries,
                folders: Vec::new(),
            });
        }

        // Sample pre-checkpoint WAL size so peak WAL pressure is faithfully captured.
        let pre_wal_bytes = optional_file_len(&wal_path)?;
        peak_wal_bytes = peak_wal_bytes.max(pre_wal_bytes);
        window_peak_wal_bytes = window_peak_wal_bytes.max(pre_wal_bytes);

        // G. Periodic WAL checkpointing (also anchored right at warmup and final cycles).
        let is_warmup = cycle == config.warmup_cycles;
        let is_final = cycle == config.cycles;
        if is_warmup || is_final || cycle % checkpoint_interval == 0 {
            let cp = checkpoint_store_wal(&store)?;
            workload.wal_checkpoints += 1;
            if cp.busy != 0 {
                workload.wal_checkpoint_busy_count += 1;
            }
        }

        // Sample RSS & WAL trajectory at warmup, final, and every `sample_interval` cycles.
        if is_warmup || is_final || cycle % sample_interval == 0 {
            let sample = capture_sample(
                cycle,
                run_start.elapsed(),
                &db_path,
                &wal_path,
                &store,
                &ui_state,
                window_peak_wal_bytes,
                is_warmup,
            )?;
            window_peak_wal_bytes = 0;

            if is_warmup {
                warmup_rss_bytes = Some(sample.rss_bytes);
                peak_post_warmup_rss_bytes = sample.rss_bytes;
            } else if cycle > config.warmup_cycles {
                peak_post_warmup_rss_bytes = peak_post_warmup_rss_bytes.max(sample.rss_bytes);
            }

            trajectory.push(sample);
        }
    }

    workload.mock_requests_served = mock_server.map_or(0, MockServerHandle::requests_served);

    let elapsed_ms = run_start.elapsed().as_secs_f64() * 1_000.0;
    let final_sample = trajectory
        .last()
        .context("soak trajectory unexpectedly empty")?;
    let warmup_rss = warmup_rss_bytes.unwrap_or(final_sample.rss_bytes);
    let final_rss = final_sample.rss_bytes;
    let peak_post_warmup_rss = peak_post_warmup_rss_bytes.max(final_rss);

    let warmup_rss_mib = bytes_to_mib(warmup_rss);
    let final_rss_mib = bytes_to_mib(final_rss);
    let peak_post_warmup_rss_mib = bytes_to_mib(peak_post_warmup_rss);
    let rss_growth_bytes = (final_rss as i128 - warmup_rss as i128)
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    let rss_growth_mib = (rss_growth_bytes as f64) / MIB;
    let rss_growth_pct = if warmup_rss > 0 {
        (rss_growth_bytes as f64 / warmup_rss as f64) * 100.0
    } else {
        0.0
    };

    let post_warmup_points: Vec<(f64, f64)> = trajectory
        .iter()
        .filter(|s| s.cycle >= config.warmup_cycles)
        .map(|s| (s.cycle as f64, s.rss_mib))
        .collect();
    let rss_slope_mib_per_100_cycles = linear_regression_slope(&post_warmup_points) * 100.0;

    let peak_wal_mib = bytes_to_mib(peak_wal_bytes);
    let final_wal_bytes = final_sample.wal_bytes;
    let final_wal_mib = bytes_to_mib(final_wal_bytes);
    let final_db_bytes = final_sample.db_bytes;
    let final_db_mib = bytes_to_mib(final_db_bytes);
    let final_ui_citations_cached = ui_state.message_citations.len();

    let evaluation = evaluate_soak_budgets(
        config,
        rss_growth_mib,
        rss_growth_pct,
        peak_wal_mib,
        final_wal_mib,
        workload.dropped_tokens,
        workload.missed_cancellations,
        final_ui_citations_cached,
    );

    Ok(SoakReport {
        hardware,
        config: config.clone(),
        elapsed_ms,
        warmup_rss_bytes: warmup_rss,
        warmup_rss_mib,
        final_rss_bytes: final_rss,
        final_rss_mib,
        peak_post_warmup_rss_bytes: peak_post_warmup_rss,
        peak_post_warmup_rss_mib,
        rss_growth_bytes,
        rss_growth_mib,
        rss_growth_pct,
        rss_slope_mib_per_100_cycles,
        peak_wal_bytes,
        peak_wal_mib,
        final_wal_bytes,
        final_wal_mib,
        final_db_bytes,
        final_db_mib,
        final_ui_citations_cached,
        workload,
        evaluation,
        trajectory,
    })
}

/// Observed terminal outcome reported by a single SSE stream or Arena column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObservedStreamOutcome {
    /// Stream terminated cleanly with `CoalescedEvent::Finished`.
    Completed,
    /// Stream terminated via `ProviderError::Cancelled` (either during `stream_chat`
    /// setup or mid-stream).
    Cancelled,
    /// Stream closed without emitting `Finished` or `ProviderError::Cancelled`.
    Truncated,
}

struct SingleStreamOutcome {
    content: String,
    reasoning: Option<String>,
    raw_tokens: usize,
    coalesced_flushes: usize,
    markdown_blocks_parsed: usize,
    usage: Option<TokenUsage>,
    latency: Option<ResponseLatency>,
    terminal_outcome: ObservedStreamOutcome,
}

#[allow(clippy::too_many_arguments)]
async fn run_single_soak_stream(
    provider: Arc<dyn LlmProvider>,
    conv_id: ConversationId,
    message_id: shale_core::MessageId,
    model_id: &str,
    max_tokens: usize,
    coalesce_window: Duration,
    cancel_mid_stream: bool,
    ui_state: &mut ShaleUiState,
) -> Result<SingleStreamOutcome> {
    let req_start = Instant::now();
    let prompt_msg = Message::user(
        conv_id,
        None,
        format!("Soak streaming probe for `{model_id}`"),
    );
    let params = ModelParams {
        max_tokens: Some(u32::try_from(max_tokens).unwrap_or(u32::MAX)),
        ..ModelParams::default()
    };
    let request = ChatRequest::new(model_id.to_owned(), vec![prompt_msg], params);
    let cancel = CancellationToken::new();

    let raw_stream = match provider.stream_chat(request, cancel.clone()).await {
        Ok(stream) => stream,
        Err(ProviderError::Cancelled) if cancel_mid_stream => {
            return Ok(SingleStreamOutcome {
                content: String::new(),
                reasoning: None,
                raw_tokens: 0,
                coalesced_flushes: 0,
                markdown_blocks_parsed: 0,
                usage: None,
                latency: None,
                terminal_outcome: ObservedStreamOutcome::Cancelled,
            });
        }
        Err(err) => {
            return Err(err).with_context(|| format!("soak stream_chat failed for `{model_id}`"));
        }
    };

    let raw_text_chunks = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&raw_text_chunks);
    let counted_stream: PartStream = Box::pin(raw_stream.inspect(move |item| {
        if let Ok(StreamPart::Text(text)) = item
            && !text.is_empty()
        {
            counter_clone.fetch_add(1, Ordering::Relaxed);
        }
    }));

    let coalesce_cfg = CoalesceConfig::new(ProviderKind::OpenAiCompatible, model_id)
        .with_window(coalesce_window)
        .with_started_at(req_start);
    let mut coalesced = coalesce_stream(counted_stream, coalesce_cfg);

    let mut content = String::with_capacity(max_tokens * 10);
    let mut reasoning = String::new();
    let mut frozen_offset = 0usize;
    let mut markdown_blocks_parsed = 0usize;
    let mut coalesced_flushes = 0usize;
    let mut usage: Option<TokenUsage> = None;
    let mut latency: Option<ResponseLatency> = None;
    let mut terminal_outcome = ObservedStreamOutcome::Truncated;
    let mut cancelled_triggered = false;

    let drain_fut = async {
        while let Some(event_res) = coalesced.next().await {
            match event_res {
                Ok(CoalescedEvent::Delta(delta)) => {
                    coalesced_flushes += 1;
                    apply_markdown_delta(
                        &mut content,
                        &mut reasoning,
                        &delta.text,
                        delta.reasoning.as_deref(),
                        &mut frozen_offset,
                        &mut markdown_blocks_parsed,
                    );
                    ui_state.apply_core_event(CoreEvent::StreamDelta {
                        conversation_id: conv_id,
                        message_id,
                        text_delta: delta.text,
                        reasoning_delta: delta.reasoning,
                    });
                    if cancel_mid_stream && !cancelled_triggered {
                        cancelled_triggered = true;
                        cancel.cancel();
                    }
                }
                Ok(
                    CoalescedEvent::TextWasReasoning
                    | CoalescedEvent::ToolCall { .. }
                    | CoalescedEvent::Image(_)
                    | CoalescedEvent::WebResults
                    | CoalescedEvent::WebCitation(_)
                    | CoalescedEvent::ReplayState { .. },
                ) => {}
                Ok(CoalescedEvent::Usage(u)) => {
                    usage = Some(u);
                }
                Ok(CoalescedEvent::Finished(summary)) => {
                    terminal_outcome = ObservedStreamOutcome::Completed;
                    if summary.usage.is_some() {
                        usage = summary.usage;
                    }
                    latency = Some(summary.latency);
                }
                Err(ProviderError::Cancelled) if cancel_mid_stream => {
                    if terminal_outcome != ObservedStreamOutcome::Completed {
                        terminal_outcome = ObservedStreamOutcome::Cancelled;
                    }
                    break;
                }
                Err(err) => {
                    return Err(anyhow::anyhow!("unexpected soak stream error: {err}"));
                }
            }
        }
        Ok(())
    };

    tokio::time::timeout(Duration::from_secs(10), drain_fut)
        .await
        .context("soak SSE stream timed out waiting for completion/cancellation")??;

    Ok(SingleStreamOutcome {
        content,
        reasoning: (!reasoning.is_empty()).then_some(reasoning),
        raw_tokens: raw_text_chunks.load(Ordering::Relaxed),
        coalesced_flushes,
        markdown_blocks_parsed,
        usage,
        latency,
        terminal_outcome,
    })
}

struct ArenaColumnOutcome {
    col_idx: usize,
    model_id: String,
    content: String,
    reasoning: Option<String>,
    raw_tokens: usize,
    flushes: usize,
    md_blocks: usize,
    usage: Option<TokenUsage>,
    latency: Option<ResponseLatency>,
    terminal_outcome: ObservedStreamOutcome,
}

struct ArenaSoakOutcome {
    session: ArenaSession,
    total_raw_tokens: usize,
    total_flushes: usize,
    total_markdown_blocks: usize,
    dropped_tokens: usize,
    completed_columns: usize,
    cancelled_columns: usize,
    missed_cancellations: usize,
}

async fn run_arena_soak_session(
    provider: Arc<dyn LlmProvider>,
    tokens_per_col: usize,
    coalesce_window: Duration,
    seed: u64,
    cancel_mid_stream: bool,
    ui_state: &mut ShaleUiState,
) -> Result<ArenaSoakOutcome> {
    let params = ModelParams {
        max_tokens: Some(u32::try_from(tokens_per_col).unwrap_or(u32::MAX)),
        ..ModelParams::default()
    };
    let columns: Vec<ArenaColumn> = MOCK_ARENA_MODELS
        .iter()
        .map(|&(id, ..)| ArenaColumn::new(ProviderKind::OpenAiCompatible, id, params.clone()))
        .collect();
    let mut session = ArenaSession::new("Soak 4-column Arena stability probe", columns)?;
    let session_id = session.id;
    ui_state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: ui_state.window_id,
        session: Box::new(session.clone()),
    });

    let shared_cancel = CancellationToken::new();
    let mut tasks = Vec::with_capacity(MOCK_ARENA_MODELS.len());

    for (col_idx, &(model_id, ..)) in MOCK_ARENA_MODELS.iter().enumerate() {
        let provider_clone = Arc::clone(&provider);
        let cancel_clone = shared_cancel.clone();
        let model_owned = model_id.to_owned();
        let params_clone = params.clone();

        tasks.push(tokio::spawn(async move {
            let req_start = Instant::now();
            let user_msg = Message::user(
                ConversationId::new(),
                None,
                format!("Arena soak column {col_idx} ({model_owned})"),
            );
            let req = ChatRequest::new(model_owned.clone(), vec![user_msg], params_clone);
            let raw_stream = provider_clone.stream_chat(req, cancel_clone.clone()).await;
            let raw_stream = match raw_stream {
                Ok(s) => s,
                Err(ProviderError::Cancelled) if cancel_mid_stream => {
                    return Ok(ArenaColumnOutcome {
                        col_idx,
                        model_id: model_owned,
                        content: String::new(),
                        reasoning: None,
                        raw_tokens: 0,
                        flushes: 0,
                        md_blocks: 0,
                        usage: None,
                        latency: None,
                        terminal_outcome: ObservedStreamOutcome::Cancelled,
                    });
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "Arena soak col {col_idx} stream_chat failed: {e}"
                    ));
                }
            };

            let raw_chunks = Arc::new(AtomicUsize::new(0));
            let raw_chunks_c = Arc::clone(&raw_chunks);
            let counted: PartStream = Box::pin(raw_stream.inspect(move |item| {
                if let Ok(StreamPart::Text(t)) = item
                    && !t.is_empty()
                {
                    raw_chunks_c.fetch_add(1, Ordering::Relaxed);
                }
            }));

            let cfg = CoalesceConfig::new(ProviderKind::OpenAiCompatible, &model_owned)
                .with_window(coalesce_window)
                .with_started_at(req_start);
            let mut coalesced = coalesce_stream(counted, cfg);

            let mut content = String::with_capacity(tokens_per_col * 10);
            let mut reasoning = String::new();
            let mut frozen_offset = 0usize;
            let mut md_blocks = 0usize;
            let mut flushes = 0usize;
            let mut usage: Option<TokenUsage> = None;
            let mut latency: Option<ResponseLatency> = None;
            let mut terminal_outcome = ObservedStreamOutcome::Truncated;

            while let Some(ev_res) = coalesced.next().await {
                match ev_res {
                    Ok(CoalescedEvent::Delta(d)) => {
                        flushes += 1;
                        apply_markdown_delta(
                            &mut content,
                            &mut reasoning,
                            &d.text,
                            d.reasoning.as_deref(),
                            &mut frozen_offset,
                            &mut md_blocks,
                        );
                        if cancel_mid_stream {
                            cancel_clone.cancel();
                        }
                    }
                    Ok(
                        CoalescedEvent::TextWasReasoning
                        | CoalescedEvent::ToolCall { .. }
                        | CoalescedEvent::Image(_)
                        | CoalescedEvent::WebResults
                        | CoalescedEvent::WebCitation(_)
                        | CoalescedEvent::ReplayState { .. },
                    ) => {}
                    Ok(CoalescedEvent::Usage(u)) => usage = Some(u),
                    Ok(CoalescedEvent::Finished(s)) => {
                        terminal_outcome = ObservedStreamOutcome::Completed;
                        if s.usage.is_some() {
                            usage = s.usage;
                        }
                        latency = Some(s.latency);
                    }
                    Err(ProviderError::Cancelled) if cancel_mid_stream => {
                        if terminal_outcome != ObservedStreamOutcome::Completed {
                            terminal_outcome = ObservedStreamOutcome::Cancelled;
                        }
                        break;
                    }
                    Err(e) => {
                        return Err(anyhow::anyhow!("Arena soak col {col_idx} error: {e}"));
                    }
                }
            }

            Ok(ArenaColumnOutcome {
                col_idx,
                model_id: model_owned,
                content,
                reasoning: (!reasoning.is_empty()).then_some(reasoning),
                raw_tokens: raw_chunks.load(Ordering::Relaxed),
                flushes,
                md_blocks,
                usage,
                latency,
                terminal_outcome,
            })
        }));
    }

    let mut total_raw_tokens = 0usize;
    let mut total_flushes = 0usize;
    let mut total_markdown_blocks = 0usize;
    let mut dropped_tokens = 0usize;
    let mut completed_columns = 0usize;
    let mut cancelled_columns = 0usize;
    let mut missed_cancellations = 0usize;

    for task in tasks {
        let col_outcome = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .context("Arena soak column task timed out")?
            .context("Arena soak column task panicked")??;

        total_raw_tokens += col_outcome.raw_tokens;
        total_flushes += col_outcome.flushes;
        total_markdown_blocks += col_outcome.md_blocks;

        let status = match col_outcome.terminal_outcome {
            ObservedStreamOutcome::Cancelled => {
                cancelled_columns += 1;
                MessageStatus::Cancelled
            }
            ObservedStreamOutcome::Completed => {
                completed_columns += 1;
                if cancel_mid_stream {
                    // Required cancellation was ignored and the column completed normally.
                    missed_cancellations += 1;
                } else {
                    let expected: String =
                        expected_response_tokens(&col_outcome.model_id, tokens_per_col, seed)
                            .concat();
                    if col_outcome.raw_tokens < tokens_per_col {
                        dropped_tokens += tokens_per_col - col_outcome.raw_tokens;
                    }
                    if col_outcome.content != expected {
                        dropped_tokens += 1;
                    }
                }
                MessageStatus::Complete
            }
            ObservedStreamOutcome::Truncated => {
                if cancel_mid_stream {
                    missed_cancellations += 1;
                } else {
                    dropped_tokens += 1;
                }
                MessageStatus::Error(
                    "Arena soak column stream ended without Finished or Cancelled terminal event"
                        .to_owned(),
                )
            }
        };

        let col_idx = col_outcome.col_idx;
        if !col_outcome.content.is_empty() || col_outcome.reasoning.is_some() {
            session.append_delta(
                col_idx,
                &col_outcome.content,
                col_outcome.reasoning.as_deref(),
            )?;
            ui_state.apply_core_event(CoreEvent::ArenaDelta {
                session_id,
                column_index: col_idx,
                text_delta: col_outcome.content,
                reasoning_delta: col_outcome.reasoning,
            });
        }
        if let Some(col) = session.columns.get_mut(col_idx) {
            col.status = status.clone();
            col.usage = col_outcome.usage;
            col.latency = col_outcome.latency;
        }
        ui_state.apply_core_event(CoreEvent::ArenaColumnFinished {
            session_id,
            column_index: col_idx,
            usage: col_outcome.usage,
            latency: col_outcome.latency,
            cost_usd: None,
            status,
        });
        // Read cached Arc<str> snapshots to exercise ArenaTextCache reuse & invalidation.
        let _ = ui_state.arena_column_content_shared(col_idx);
    }

    Ok(ArenaSoakOutcome {
        session,
        total_raw_tokens,
        total_flushes,
        total_markdown_blocks,
        dropped_tokens,
        completed_columns,
        cancelled_columns,
        missed_cancellations,
    })
}

fn apply_markdown_delta(
    committed_content: &mut String,
    committed_reasoning: &mut String,
    text_delta: &str,
    reasoning_delta: Option<&str>,
    frozen_byte_offset: &mut usize,
    markdown_blocks_parsed: &mut usize,
) {
    if let Some(reasoning) = reasoning_delta {
        committed_reasoning.push_str(reasoning);
    }
    if !text_delta.is_empty() {
        committed_content.push_str(text_delta);
        let active_slice = committed_content.get(*frozen_byte_offset..).unwrap_or("");
        let (rel_frozen, active_tail) = split_frozen_and_tail(active_slice);
        if rel_frozen > 0 {
            let newly_frozen = active_slice.get(..rel_frozen).unwrap_or("");
            let frozen_blocks = split_markdown_blocks(newly_frozen);
            *markdown_blocks_parsed += frozen_blocks.len();
            *frozen_byte_offset += rel_frozen;
            std::hint::black_box(&frozen_blocks);
        }
        let tail_blocks = split_markdown_blocks(active_tail);
        *markdown_blocks_parsed += tail_blocks.len();
        std::hint::black_box(&tail_blocks);
    }
}

fn create_seeded_branching_conversation(store: &Store, index: usize) -> Result<ConversationId> {
    let mut conv = Conversation::new(format!("Soak Thread #{index:04}"));
    let conv_id = conv.id;

    let u1 = Message::user(
        conv_id,
        None,
        format!("Seed prompt #{index}: describe SQLite WAL checkpoint truncation and FTS5 search."),
    );
    let a1 = Message::assistant(
        conv_id,
        Some(u1.id),
        ProviderKind::OpenAiCompatible,
        MOCK_ARENA_MODELS[0].0,
        "SQLite WAL mode keeps concurrent readers non-blocking and reclaims frames via TRUNCATE checkpoints.",
        MessageStatus::Complete,
    );
    let a1_alt = Message::assistant(
        conv_id,
        Some(u1.id),
        ProviderKind::OpenAiCompatible,
        MOCK_ARENA_MODELS[1].0,
        "Alternate branch: FTS5 porter unicode61 indexes update atomically inside WAL transactions.",
        MessageStatus::Complete,
    );
    conv.active_leaf = Some(a1.id);

    let tree = ConversationTree::from_messages(conv, vec![u1, a1, a1_alt])
        .context("failed to construct seeded soak ConversationTree")?;
    store.save_tree(&tree)?;
    Ok(conv_id)
}

#[allow(clippy::too_many_arguments)]
fn capture_sample(
    cycle: usize,
    elapsed: Duration,
    db_path: &Path,
    wal_path: &Path,
    store: &Store,
    ui_state: &ShaleUiState,
    peak_wal_since_prev_bytes: u64,
    is_warmup_anchor: bool,
) -> Result<SoakSample> {
    let rss_bytes = current_process_rss_bytes().unwrap_or(0);
    let pss_kb = read_self_pss_kb();
    let db_bytes = required_file_len(db_path)?;
    let wal_bytes = optional_file_len(wal_path)?;
    let stored_conversations = store.list_conversations()?.len();
    let stored_messages = store.count_messages()?;
    let ui_citations_cached = ui_state.message_citations.len();

    Ok(SoakSample {
        cycle,
        elapsed_ms: elapsed.as_secs_f64() * 1_000.0,
        rss_bytes,
        rss_mib: bytes_to_mib(rss_bytes),
        pss_kb,
        db_bytes,
        wal_bytes,
        peak_wal_since_prev_bytes: peak_wal_since_prev_bytes.max(wal_bytes),
        stored_conversations,
        stored_messages,
        ui_citations_cached,
        is_warmup_anchor,
    })
}

#[allow(clippy::too_many_arguments)]
fn evaluate_soak_budgets(
    config: &SoakConfig,
    rss_growth_mib: f64,
    rss_growth_pct: f64,
    peak_wal_mib: f64,
    final_wal_mib: f64,
    dropped_tokens: usize,
    missed_cancellations: usize,
    final_ui_citations_cached: usize,
) -> SoakBudgetEvaluation {
    let rss_growth_within_mib_budget = rss_growth_mib <= config.max_rss_growth_mib;
    let rss_growth_within_pct_budget = rss_growth_pct <= config.max_rss_growth_pct;
    let rss_within_budget = rss_growth_within_mib_budget && rss_growth_within_pct_budget;
    let wal_within_budget =
        peak_wal_mib <= config.max_wal_mib && final_wal_mib <= config.max_wal_mib;
    let zero_dropped_tokens = dropped_tokens == 0;
    let cancellations_honored = missed_cancellations == 0;
    let caches_bounded = final_ui_citations_cached <= SOAK_MAX_UI_CITATIONS;

    let mut failure_reasons = Vec::new();
    if !rss_within_budget {
        failure_reasons.push(format!(
            "post-warmup RSS grew by {rss_growth_mib:+.2} MiB ({rss_growth_pct:+.1}%), exceeding budget (<= {:.2} MiB and <= {:.1}%)",
            config.max_rss_growth_mib, config.max_rss_growth_pct
        ));
    }
    if !wal_within_budget {
        failure_reasons.push(format!(
            "SQLite WAL size exceeded budget <= {:.2} MiB (peak={peak_wal_mib:.2} MiB, final={final_wal_mib:.2} MiB)",
            config.max_wal_mib
        ));
    }
    if !zero_dropped_tokens {
        failure_reasons.push(format!(
            "detected {dropped_tokens} dropped or mismatched tokens across completed SSE/Arena streams"
        ));
    }
    if !cancellations_honored {
        failure_reasons.push(format!(
            "detected {missed_cancellations} required cancellation stream(s)/column(s) that did not terminate as cancelled"
        ));
    }
    if !caches_bounded {
        failure_reasons.push(format!(
            "ShaleUiState::message_citations grew to {final_ui_citations_cached} entries (cap <= {SOAK_MAX_UI_CITATIONS})"
        ));
    }

    let passed = failure_reasons.is_empty();
    SoakBudgetEvaluation {
        rss_growth_within_mib_budget,
        rss_growth_within_pct_budget,
        rss_within_budget,
        wal_within_budget,
        zero_dropped_tokens,
        cancellations_honored,
        caches_bounded,
        passed,
        failure_reasons,
    }
}

/// Computes ordinary least squares slope (`dy/dx`) over `(x, y)` points.
/// Returns `0.0` when fewer than 2 distinct `x` values are present.
#[must_use]
pub fn linear_regression_slope(points: &[(f64, f64)]) -> f64 {
    if points.len() < 2 {
        return 0.0;
    }
    let n = points.len() as f64;
    let mean_x = points.iter().map(|(x, _)| *x).sum::<f64>() / n;
    let mean_y = points.iter().map(|(_, y)| *y).sum::<f64>() / n;
    let mut num = 0.0;
    let mut den = 0.0;
    for &(x, y) in points {
        let dx = x - mean_x;
        num += dx * (y - mean_y);
        den += dx * dx;
    }
    if den.abs() <= f64::EPSILON {
        0.0
    } else {
        num / den
    }
}

/// Serializes a [`SoakReport`] as pretty-printed JSON.
pub fn format_soak_json(report: &SoakReport) -> Result<String> {
    serde_json::to_string_pretty(report).context("failed to serialize soak benchmark report JSON")
}

/// Formats a [`SoakReport`] as a publication-grade Markdown trajectory report.
#[must_use]
pub fn format_soak_markdown(report: &SoakReport) -> String {
    let hw = &report.hardware;
    let cfg = &report.config;
    let eval = &report.evaluation;
    let w = &report.workload;
    let mut md = String::with_capacity(4096);

    md.push_str("# Shale Soak Memory & WAL Stability Report\n\n");
    let _ = writeln!(
        md,
        "**Verdict:** **{}** ({} cycles, warmup anchor @ cycle {}, elapsed {:.2} s)\n",
        if eval.passed { "PASS" } else { "FAIL" },
        cfg.cycles,
        cfg.warmup_cycles,
        report.elapsed_ms / 1_000.0
    );

    if !eval.failure_reasons.is_empty() {
        md.push_str("### Budget Failures\n\n");
        for reason in &eval.failure_reasons {
            let _ = writeln!(md, "- {reason}");
        }
        md.push('\n');
    }

    md.push_str("## Host & Build Environment\n\n");
    md.push_str("| Property | Value |\n");
    md.push_str("| --- | --- |\n");
    let _ = writeln!(md, "| Timestamp (UTC) | `{}` |", hw.timestamp_utc);
    let _ = writeln!(md, "| Operating System | {} (`{}`) |", hw.os, hw.kernel);
    let _ = writeln!(md, "| Architecture | `{}` |", hw.arch);
    let _ = writeln!(md, "| CPU | {} |", hw.cpu_summary());
    let _ = writeln!(md, "| System RAM | {} MiB |", hw.total_ram_mb);
    let _ = writeln!(md, "| Rust Toolchain | `{}` |", hw.rustc_version);
    let _ = writeln!(md, "| Build Profile | `{}` |", hw.build_profile);
    let _ = writeln!(md, "| Deterministic Seed | `0x{:016X}` |\n", cfg.seed);

    md.push_str("## Stability Budgets & Summary\n\n");
    md.push_str("| Metric | Observed | Budget | Status |\n");
    md.push_str("| --- | ---: | ---: | :---: |\n");
    let _ = writeln!(
        md,
        "| Warmup Anchor RSS (cycle {}) | {:.2} MiB | baseline | — |",
        cfg.warmup_cycles, report.warmup_rss_mib
    );
    let _ = writeln!(
        md,
        "| Final RSS (cycle {}) | {:.2} MiB | — | — |",
        cfg.cycles, report.final_rss_mib
    );
    let _ = writeln!(
        md,
        "| Post-Warmup Peak RSS | {:.2} MiB | — | — |",
        report.peak_post_warmup_rss_mib
    );
    let _ = writeln!(
        md,
        "| Post-Warmup RSS Growth | {:+.2} MiB ({:+.1}%) | <= {:.2} MiB and <= {:.1}% | **{}** |",
        report.rss_growth_mib,
        report.rss_growth_pct,
        cfg.max_rss_growth_mib,
        cfg.max_rss_growth_pct,
        if eval.rss_within_budget {
            "PASS"
        } else {
            "FAIL"
        }
    );
    let _ = writeln!(
        md,
        "| Post-Warmup RSS Slope | {:+.3} MiB / 100 cycles | ~0 MiB / 100 cycles | — |",
        report.rss_slope_mib_per_100_cycles
    );
    let _ = writeln!(
        md,
        "| SQLite Peak / Final WAL | {:.2} / {:.2} MiB | <= {:.2} MiB | **{}** |",
        report.peak_wal_mib,
        report.final_wal_mib,
        cfg.max_wal_mib,
        if eval.wal_within_budget {
            "PASS"
        } else {
            "FAIL"
        }
    );
    let _ = writeln!(
        md,
        "| Final SQLite DB Size | {:.2} MiB | steady-state | — |",
        report.final_db_mib
    );
    let _ = writeln!(
        md,
        "| Dropped / Mismatched Tokens | {} | 0 | **{}** |",
        w.dropped_tokens,
        if eval.zero_dropped_tokens {
            "PASS"
        } else {
            "FAIL"
        }
    );
    let _ = writeln!(
        md,
        "| Missed Required Cancellations | {} | 0 | **{}** |",
        w.missed_cancellations,
        if eval.cancellations_honored {
            "PASS"
        } else {
            "FAIL"
        }
    );
    let _ = writeln!(
        md,
        "| Cached UI Message Citations | {} | <= {SOAK_MAX_UI_CITATIONS} | **{}** |\n",
        report.final_ui_citations_cached,
        if eval.caches_bounded { "PASS" } else { "FAIL" }
    );

    md.push_str("## Workload Counters\n\n");
    md.push_str("| Subsystem Action | Count |\n");
    md.push_str("| --- | ---: |\n");
    let _ = writeln!(md, "| Completed SSE Streams | {} |", w.completed_streams);
    let _ = writeln!(
        md,
        "| Mid-Stream SSE Cancellations | {} |",
        w.cancelled_streams
    );
    let _ = writeln!(
        md,
        "| Missed Required Cancellations | {} |",
        w.missed_cancellations
    );
    let _ = writeln!(
        md,
        "| Total Tokens Streamed | {} |",
        w.total_tokens_streamed
    );
    let _ = writeln!(
        md,
        "| Coalesced Stream Flushes | {} |",
        w.total_coalesced_flushes
    );
    let _ = writeln!(
        md,
        "| Markdown Blocks Parsed | {} |",
        w.total_markdown_blocks_parsed
    );
    let _ = writeln!(
        md,
        "| Conversation Switches | {} |",
        w.conversation_switches
    );
    let _ = writeln!(
        md,
        "| Branch Creations / Switches | {} / {} |",
        w.branch_creations, w.branch_switches
    );
    let _ = writeln!(
        md,
        "| Conversations Rotated | {} |",
        w.conversations_rotated
    );
    let _ = writeln!(
        md,
        "| 4-Column Arena Runs / Cancellations | {} / {} |",
        w.arena_runs, w.arena_cancellations
    );
    let _ = writeln!(
        md,
        "| Local RAG Queries (with hits) | {} ({}) |",
        w.rag_queries, w.rag_queries_with_hits
    );
    let _ = writeln!(md, "| Incremental RAG Re-Indexes | {} |", w.rag_reindexes);
    let _ = writeln!(md, "| SQLite FTS5 Queries | {} |", w.fts_queries);
    let _ = writeln!(
        md,
        "| SQLite WAL Checkpoints (busy) | {} ({}) |",
        w.wal_checkpoints, w.wal_checkpoint_busy_count
    );
    let _ = writeln!(
        md,
        "| Mock SSE Server Requests Served | {} |\n",
        w.mock_requests_served
    );

    md.push_str("## RSS & WAL Trajectory\n\n");
    md.push_str("| Cycle | Elapsed (s) | RSS (MiB) | PSS (MiB) | DB (MiB) | WAL (MiB) | Peak Window WAL (MiB) | Chats | Messages | Citations |\n");
    md.push_str("| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for s in &report.trajectory {
        let cycle_label = if s.is_warmup_anchor {
            format!("{} (warmup)", s.cycle)
        } else {
            s.cycle.to_string()
        };
        let pss_str = s.pss_kb.map_or_else(
            || "—".to_owned(),
            |kb| format!("{:.2}", (kb as f64) / 1_024.0),
        );
        let _ = writeln!(
            md,
            "| {} | {:.2} | {:.2} | {} | {:.2} | {:.3} | {:.3} | {} | {} | {} |",
            cycle_label,
            s.elapsed_ms / 1_000.0,
            s.rss_mib,
            pss_str,
            bytes_to_mib(s.db_bytes),
            bytes_to_mib(s.wal_bytes),
            bytes_to_mib(s.peak_wal_since_prev_bytes),
            s.stored_conversations,
            s.stored_messages,
            s.ui_citations_cached
        );
    }

    md
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Reads the byte length of a file that is expected to exist (such as the main SQLite DB).
fn required_file_len(path: &Path) -> Result<u64> {
    let meta = fs::metadata(path)
        .with_context(|| format!("failed to read file metadata for {}", path.display()))?;
    Ok(meta.len())
}

/// Reads the byte length of an optional sidecar file (such as SQLite `-wal`).
///
/// Missing files (`ErrorKind::NotFound`) are expected after a `TRUNCATE` checkpoint and
/// return `Ok(0)`. Permission errors and other metadata I/O failures are surfaced with the
/// offending path and underlying OS error so measurement failures never look like a healthy zero.
fn optional_file_len(path: &Path) -> Result<u64> {
    optional_file_len_with(path, |p| fs::metadata(p).map(|m| m.len()))
}

fn optional_file_len_with<F>(path: &Path, stat_len: F) -> Result<u64>
where
    F: FnOnce(&Path) -> std::io::Result<u64>,
{
    match stat_len(path) {
        Ok(len) => Ok(len),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(anyhow::Error::new(err))
            .with_context(|| format!("failed to read file metadata for {}", path.display())),
    }
}

pub(crate) fn bytes_to_mib(bytes: u64) -> f64 {
    (bytes as f64) / MIB
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;

    use shale_core::ModelInfo;
    use shale_providers::FinishReason;

    use super::*;

    /// Deterministic in-memory mock provider for testing cancellation sensitivity.
    struct MockSoakProvider {
        seed: u64,
        honor_cancellation: bool,
    }

    impl MockSoakProvider {
        fn honoring_cancel(seed: u64) -> Self {
            Self {
                seed,
                honor_cancellation: true,
            }
        }

        fn ignoring_cancel(seed: u64) -> Self {
            Self {
                seed,
                honor_cancellation: false,
            }
        }
    }

    impl LlmProvider for MockSoakProvider {
        fn kind(&self) -> ProviderKind {
            ProviderKind::OpenAiCompatible
        }

        fn list_models<'life0, 'async_trait>(
            &'life0 self,
        ) -> Pin<
            Box<dyn Future<Output = Result<Vec<ModelInfo>, ProviderError>> + Send + 'async_trait>,
        >
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn stream_chat<'life0, 'async_trait>(
            &'life0 self,
            req: ChatRequest,
            cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = Result<PartStream, ProviderError>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            let seed = self.seed;
            let honor_cancellation = self.honor_cancellation;
            Box::pin(async move {
                if honor_cancellation && cancel.is_cancelled() {
                    return Err(ProviderError::Cancelled);
                }
                let token_count = req
                    .params
                    .max_tokens
                    .map_or(16, |v| usize::try_from(v).unwrap_or(16).max(2));
                let tokens = expected_response_tokens(&req.model, token_count, seed);
                let stream: PartStream = Box::pin(futures::stream::unfold(
                    (tokens.into_iter(), false, false),
                    move |(mut iter, mut finished, mut sent_any)| {
                        let cancel = cancel.clone();
                        async move {
                            if finished {
                                return None;
                            }
                            if honor_cancellation && cancel.is_cancelled() {
                                finished = true;
                                return Some((
                                    Err(ProviderError::Cancelled),
                                    (iter, finished, sent_any),
                                ));
                            }
                            if sent_any {
                                tokio::task::yield_now().await;
                                if honor_cancellation && cancel.is_cancelled() {
                                    finished = true;
                                    return Some((
                                        Err(ProviderError::Cancelled),
                                        (iter, finished, sent_any),
                                    ));
                                }
                            }
                            if let Some(tok) = iter.next() {
                                sent_any = true;
                                Some((Ok(StreamPart::Text(tok)), (iter, finished, sent_any)))
                            } else {
                                finished = true;
                                Some((
                                    Ok(StreamPart::Finish(FinishReason::Stop)),
                                    (iter, finished, sent_any),
                                ))
                            }
                        }
                    },
                ));
                Ok(stream)
            })
        }

        fn health_check<'life0, 'async_trait>(
            &'life0 self,
        ) -> Pin<Box<dyn Future<Output = Result<bool, ProviderError>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(true) })
        }
    }

    #[test]
    fn linear_regression_slope_handles_flat_rising_and_degenerate_series() {
        assert_eq!(linear_regression_slope(&[]), 0.0);
        assert_eq!(linear_regression_slope(&[(10.0, 50.0)]), 0.0);
        assert_eq!(linear_regression_slope(&[(10.0, 50.0), (10.0, 60.0)]), 0.0);

        let flat = vec![(50.0, 42.0), (100.0, 42.0), (200.0, 42.0)];
        assert!(linear_regression_slope(&flat).abs() < 1e-9);

        // +0.05 MiB per cycle => +5.0 MiB per 100 cycles.
        let rising = vec![(50.0, 40.0), (150.0, 45.0), (250.0, 50.0)];
        assert!((linear_regression_slope(&rising) * 100.0 - 5.0).abs() < 1e-6);
    }

    #[test]
    fn soak_config_validation_rejects_invalid_ranges() {
        let mut cfg = SoakConfig::default();
        assert!(cfg.validate().is_ok());

        cfg.warmup_cycles = cfg.cycles;
        assert!(cfg.validate().is_err());

        cfg.warmup_cycles = 0;
        assert!(cfg.validate().is_err());

        cfg.warmup_cycles = 10;
        cfg.max_rss_growth_mib = -1.0;
        assert!(cfg.validate().is_err());

        cfg.max_rss_growth_mib = 15.0;
        cfg.max_wal_mib = 0.0;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn evaluate_soak_budgets_flags_rss_wal_tokens_cancellations_and_cache_violations() {
        let cfg = SoakConfig::default();
        let ok = evaluate_soak_budgets(&cfg, 2.5, 4.0, 1.2, 0.0, 0, 0, SOAK_MAX_UI_CITATIONS);
        assert!(ok.passed);
        assert!(ok.cancellations_honored);
        assert!(ok.failure_reasons.is_empty());

        let bad = evaluate_soak_budgets(
            &cfg,
            22.0,
            40.0,
            20.0,
            18.0,
            3,
            2,
            SOAK_MAX_UI_CITATIONS + 1,
        );
        assert!(!bad.passed);
        assert!(!bad.rss_within_budget);
        assert!(!bad.wal_within_budget);
        assert!(!bad.zero_dropped_tokens);
        assert!(!bad.cancellations_honored);
        assert!(!bad.caches_bounded);
        assert_eq!(bad.failure_reasons.len(), 5);
    }

    #[test]
    fn optional_file_len_returns_zero_for_not_found_and_length_for_existing_file() {
        let dir = TempDir::new().expect("temp dir");
        let missing_wal = dir.path().join("shale_soak.sqlite-wal");
        assert_eq!(
            optional_file_len(&missing_wal).expect("NotFound WAL must return 0"),
            0
        );

        let present_wal = dir.path().join("present.sqlite-wal");
        let payload = b"wal-header-and-frames";
        fs::write(&present_wal, payload).expect("write WAL fixture");
        assert_eq!(
            optional_file_len(&present_wal).expect("existing WAL length"),
            payload.len() as u64
        );
        assert_eq!(
            required_file_len(&present_wal).expect("existing DB length"),
            payload.len() as u64
        );
    }

    #[test]
    fn optional_file_len_surfaces_metadata_failures_with_path_and_error() {
        let wal_path = PathBuf::from("/var/lib/shale/protected.sqlite-wal");
        let err = optional_file_len_with(&wal_path, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "simulated permission denied reading WAL metadata",
            ))
        })
        .expect_err("non-NotFound metadata failure must not be treated as zero");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("protected.sqlite-wal"),
            "error should include WAL path, got: {rendered}"
        );
        assert!(
            rendered.contains("simulated permission denied reading WAL metadata"),
            "error should include underlying I/O cause, got: {rendered}"
        );

        let dir = TempDir::new().expect("temp dir");
        let missing_db = dir.path().join("missing.sqlite");
        let db_err = required_file_len(&missing_db)
            .expect_err("missing main DB file must fail required_file_len");
        assert!(format!("{db_err:#}").contains("missing.sqlite"));

        #[cfg(unix)]
        {
            // Traversing through a regular file triggers ENOTDIR (not NotFound) even under root.
            let regular_file = dir.path().join("not_a_directory");
            fs::write(&regular_file, b"x").expect("write regular file");
            let impossible_wal = regular_file.join("shale.sqlite-wal");
            let real_err = optional_file_len(&impossible_wal)
                .expect_err("ENOTDIR metadata error must surface instead of returning 0");
            assert!(format!("{real_err:#}").contains("shale.sqlite-wal"));
        }
    }

    #[tokio::test]
    async fn single_stream_and_arena_report_observed_outcomes_when_cancellation_is_ignored() {
        let seed = DEFAULT_SEED;
        let ignoring: Arc<dyn LlmProvider> = Arc::new(MockSoakProvider::ignoring_cancel(seed));
        let honoring: Arc<dyn LlmProvider> = Arc::new(MockSoakProvider::honoring_cancel(seed));

        let mut ui_state = ShaleUiState::default();
        let ignored_single = run_single_soak_stream(
            Arc::clone(&ignoring),
            ConversationId::new(),
            shale_core::MessageId::new(),
            MOCK_ARENA_MODELS[0].0,
            12,
            Duration::ZERO,
            true,
            &mut ui_state,
        )
        .await
        .expect("ignoring single stream should return observed outcome");
        assert_eq!(
            ignored_single.terminal_outcome,
            ObservedStreamOutcome::Completed,
            "stream that finished normally must report Completed, not Cancelled"
        );

        let ignored_arena =
            run_arena_soak_session(ignoring, 12, Duration::ZERO, seed, true, &mut ui_state)
                .await
                .expect("ignoring arena session should return observed outcomes");
        assert_eq!(ignored_arena.cancelled_columns, 0);
        assert_eq!(ignored_arena.completed_columns, MOCK_ARENA_MODELS.len());
        assert_eq!(ignored_arena.missed_cancellations, MOCK_ARENA_MODELS.len());
        assert!(
            ignored_arena
                .session
                .columns
                .iter()
                .all(|c| c.status == MessageStatus::Complete),
            "Arena columns that completed normally must not be stamped Cancelled"
        );

        let honored_single = run_single_soak_stream(
            Arc::clone(&honoring),
            ConversationId::new(),
            shale_core::MessageId::new(),
            MOCK_ARENA_MODELS[0].0,
            12,
            Duration::ZERO,
            true,
            &mut ui_state,
        )
        .await
        .expect("honoring single stream should cancel cleanly");
        assert_eq!(
            honored_single.terminal_outcome,
            ObservedStreamOutcome::Cancelled
        );

        let honored_arena =
            run_arena_soak_session(honoring, 12, Duration::ZERO, seed, true, &mut ui_state)
                .await
                .expect("honoring arena session should cancel cleanly");
        assert_eq!(honored_arena.cancelled_columns, MOCK_ARENA_MODELS.len());
        assert_eq!(honored_arena.completed_columns, 0);
        assert_eq!(honored_arena.missed_cancellations, 0);
        assert!(
            honored_arena
                .session
                .columns
                .iter()
                .all(|c| c.status == MessageStatus::Cancelled)
        );
    }

    #[tokio::test]
    async fn soak_gate_fails_when_provider_ignores_cancellation() {
        let mut cfg = SoakConfig::smoke(20, 5);
        cfg.tokens_per_stream = 12;
        cfg.knowledge_docs = 8;

        let ignoring: Arc<dyn LlmProvider> = Arc::new(MockSoakProvider::ignoring_cancel(cfg.seed));
        let failed_report = run_soak_with_provider(&cfg, ignoring, None)
            .await
            .expect("soak run with ignoring provider should produce a failing report");

        assert!(
            !failed_report.evaluation.cancellations_honored,
            "ignoring cancellation must fail cancellations_honored"
        );
        assert!(
            !failed_report.evaluation.passed,
            "normal finish on required cancellation cycles must fail the soak gate"
        );
        assert_eq!(
            failed_report.workload.cancelled_streams, 0,
            "cancelled_streams must not increment when streams finish normally"
        );
        assert_eq!(
            failed_report.workload.arena_cancellations, 0,
            "arena_cancellations must not increment when Arena columns finish normally"
        );
        // 20 cycles with cancel_interval=3 => 6 single-stream cancels (3,6,9,12,15,18)
        // + cycle 20 Arena cancel (4 columns) = 10 missed cancellations.
        assert_eq!(failed_report.workload.missed_cancellations, 10);
        assert!(
            failed_report
                .evaluation
                .failure_reasons
                .iter()
                .any(|r| r.contains("cancellation")),
            "failure_reasons should explain missed cancellations: {:?}",
            failed_report.evaluation.failure_reasons
        );

        let honoring: Arc<dyn LlmProvider> = Arc::new(MockSoakProvider::honoring_cancel(cfg.seed));
        let passing_report = run_soak_with_provider(&cfg, honoring, None)
            .await
            .expect("soak run with honoring provider should succeed");

        assert!(passing_report.evaluation.cancellations_honored);
        assert_eq!(passing_report.workload.missed_cancellations, 0);
        assert_eq!(passing_report.workload.cancelled_streams, 6);
        assert_eq!(passing_report.workload.arena_cancellations, 1);
        assert_eq!(passing_report.workload.dropped_tokens, 0);
    }
}
