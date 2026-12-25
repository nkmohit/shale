//! Engine-driven leak soak (`shale-bench soak --engine`).
//!
//! [`crate::soak`] drives providers, the store, and UI state directly, so it cannot see
//! a leak inside `ShaleEngine`. This mode starts the real engine against mock SSE
//! servers, drives it only through [`AppCommand`]s, and checks after every cycle that
//! its registries drained to zero or stayed within their caps.
//!
//! Registry counts are the primary signal: a map that forgets to prune a few hundred
//! bytes per turn disappears in RSS noise, but its length does not. RSS growth is still
//! gated to catch leaks outside the counted registries.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use shale_app::{EngineConfig, EngineHandle, EngineRegistrySnapshot, ShaleEngine};
use shale_core::{
    AppCommand, ArenaTarget, Conversation, ConversationId, ConversationTree, CoreEvent, Message,
    MessageStatus, ModelParams, ProviderConfig, ProviderId, ProviderKind,
};
use shale_store::{MemorySecretStore, Store};
use tempfile::TempDir;

use crate::budgets::{
    DEFAULT_SOAK_MAX_RSS_GROWTH_MIB, DEFAULT_SOAK_MAX_RSS_GROWTH_PCT, SOAK_MAX_ENGINE_CACHED_TREES,
    SOAK_MAX_ENGINE_COST_SUMMARIES, SOAK_MAX_ENGINE_HTTP_CLIENTS, SOAK_MAX_ENGINE_PROVIDER_CLIENTS,
    SOAK_MAX_ENGINE_TASK_GROWTH, SOAK_MAX_ENGINE_TERMINAL_SNAPSHOTS,
};
use crate::hardware::{HardwareInfo, current_process_rss_bytes};
use crate::mock_server::{
    MOCK_ARENA_MODELS, MockServerConfig, MockServerHandle, spawn_mock_server,
};
use crate::seed::DEFAULT_SEED;
use crate::soak::{DEFAULT_SOAK_CYCLES, DEFAULT_SOAK_WARMUP, MIB, bytes_to_mib};

/// Conversations streamed into, in rotation. Exceeds the terminal snapshot cap so that
/// an engine that never evicts a snapshot ends up over the cap.
const CONVERSATION_POOL: usize = SOAK_MAX_ENGINE_TERMINAL_SNAPSHOTS + 8;

/// Chat turns sent per cycle, each to the next conversation in the pool.
const TURNS_PER_CYCLE: usize = 2;

/// Smallest warmup that streams into every pooled conversation once, which puts each
/// capped registry at its steady-state size before the RSS and task baselines are taken.
pub const MIN_ENGINE_SOAK_WARMUP: usize = CONVERSATION_POOL.div_ceil(TURNS_PER_CYCLE);

/// Upper bound on waiting for one expected engine event.
const EVENT_TIMEOUT: Duration = Duration::from_secs(30);

/// Upper bound on waiting for in-flight registries to drain once a cycle's work is done.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(10);

/// The slow server needs about eight seconds per response, so a stop command sent after
/// the first delta always arrives mid-stream.
const SLOW_TOKENS_PER_SEC: f64 = 10.0;
const SLOW_TOKENS_PER_RESPONSE: usize = 80;

/// Configuration for [`run_engine_soak`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSoakConfig {
    /// Deterministic seed for the mock SSE servers.
    pub seed: u64,
    /// Total cycles to execute, including warmup.
    pub cycles: usize,
    /// Cycle at which RSS and live task baselines are taken.
    pub warmup_cycles: usize,
    /// Maximum allowed post-warmup RSS growth in MiB.
    pub max_rss_growth_mib: f64,
    /// Maximum allowed post-warmup RSS growth relative to warmup RSS, in percent.
    pub max_rss_growth_pct: f64,
    /// Record a trajectory sample every N cycles (warmup and final are always sampled).
    pub sample_interval: usize,
    /// Stop one chat turn mid-stream every N cycles.
    pub cancel_interval: usize,
    /// Run a 4-column Arena every N cycles; every second run is stopped mid-stream.
    pub arena_interval: usize,
    /// Compact a branch every N cycles.
    pub compact_interval: usize,
    /// Tokens per completed mock response.
    pub tokens_per_stream: usize,
    /// Token emission rate of the mock server that serves completed responses.
    pub mock_tps: f64,
    /// Mock time-to-first-token in milliseconds.
    pub mock_ttft_ms: u64,
}

impl Default for EngineSoakConfig {
    fn default() -> Self {
        Self {
            seed: DEFAULT_SEED,
            cycles: DEFAULT_SOAK_CYCLES,
            warmup_cycles: DEFAULT_SOAK_WARMUP,
            max_rss_growth_mib: DEFAULT_SOAK_MAX_RSS_GROWTH_MIB,
            max_rss_growth_pct: DEFAULT_SOAK_MAX_RSS_GROWTH_PCT,
            sample_interval: 10,
            cancel_interval: 3,
            arena_interval: 5,
            compact_interval: 4,
            tokens_per_stream: 48,
            mock_tps: 4_000.0,
            mock_ttft_ms: 2,
        }
    }
}

impl EngineSoakConfig {
    /// Validates configuration invariants before the engine starts.
    pub fn validate(&self) -> Result<()> {
        if self.warmup_cycles < MIN_ENGINE_SOAK_WARMUP {
            bail!(
                "engine soak `--warmup` must be at least {MIN_ENGINE_SOAK_WARMUP} so that every registry reaches its cap before the baseline, got {}",
                self.warmup_cycles
            );
        }
        if self.warmup_cycles >= self.cycles {
            bail!(
                "engine soak `--warmup` ({}) must be below `--cycles` ({})",
                self.warmup_cycles,
                self.cycles
            );
        }
        for (flag, value) in [
            ("--max-rss-growth-mib", self.max_rss_growth_mib),
            ("--max-rss-growth-pct", self.max_rss_growth_pct),
        ] {
            if !value.is_finite() || value <= 0.0 {
                bail!("engine soak `{flag}` must be positive and finite, got {value}");
            }
        }
        Ok(())
    }
}

/// Serializable copy of [`EngineRegistrySnapshot`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineRegistryCounts {
    pub active_streams: usize,
    pub terminal_snapshots: usize,
    pub command_lanes: usize,
    pub cached_trees: usize,
    pub tree_versions: usize,
    pub provider_clients: usize,
    pub provider_resolutions: usize,
    pub http_clients: usize,
    pub active_arenas: usize,
    pub active_compactions: usize,
    pub background_tasks: usize,
    pub cost_summaries: usize,
    pub alive_tasks: usize,
}

impl From<EngineRegistrySnapshot> for EngineRegistryCounts {
    fn from(snapshot: EngineRegistrySnapshot) -> Self {
        // Destructured without `..` so a new engine counter cannot be left out silently.
        let EngineRegistrySnapshot {
            active_streams,
            terminal_snapshots,
            command_lanes,
            cached_trees,
            tree_versions,
            provider_clients,
            provider_resolutions,
            http_clients,
            active_arenas,
            active_compactions,
            background_tasks,
            cost_summaries,
            alive_tasks,
        } = snapshot;
        Self {
            active_streams,
            terminal_snapshots,
            command_lanes,
            cached_trees,
            tree_versions,
            provider_clients,
            provider_resolutions,
            http_clients,
            active_arenas,
            active_compactions,
            background_tasks,
            cost_summaries,
            alive_tasks,
        }
    }
}

impl EngineRegistryCounts {
    /// Every counted registry with its ceiling between cycles. `alive_tasks` is gated on
    /// growth instead, because its resting value depends on idle connections.
    #[must_use]
    pub const fn with_limits(&self) -> [(&'static str, usize, usize); 12] {
        [
            ("active streams", self.active_streams, 0),
            ("command lanes", self.command_lanes, 0),
            ("provider resolutions", self.provider_resolutions, 0),
            ("active arenas", self.active_arenas, 0),
            ("active compactions", self.active_compactions, 0),
            ("background tasks", self.background_tasks, 0),
            (
                "terminal snapshots",
                self.terminal_snapshots,
                SOAK_MAX_ENGINE_TERMINAL_SNAPSHOTS,
            ),
            (
                "cached trees",
                self.cached_trees,
                SOAK_MAX_ENGINE_CACHED_TREES,
            ),
            // The engine sets no cap: one entry per conversation written to, and the soak
            // writes only to its pool.
            ("tree versions", self.tree_versions, CONVERSATION_POOL),
            (
                "provider clients",
                self.provider_clients,
                SOAK_MAX_ENGINE_PROVIDER_CLIENTS,
            ),
            (
                "HTTP clients",
                self.http_clients,
                SOAK_MAX_ENGINE_HTTP_CLIENTS,
            ),
            (
                "cost summaries",
                self.cost_summaries,
                SOAK_MAX_ENGINE_COST_SUMMARIES,
            ),
        ]
    }

    /// First registry above its ceiling, as a readable failure reason.
    fn first_violation(&self) -> Option<String> {
        self.with_limits()
            .into_iter()
            .find(|(_, count, limit)| count > limit)
            .map(|(name, count, limit)| {
                format!("engine registry `{name}` holds {count} entries (cap <= {limit})")
            })
    }
}

/// Trajectory sample taken after a cycle settled.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineSoakSample {
    pub cycle: usize,
    pub elapsed_ms: f64,
    pub rss_bytes: u64,
    pub registries: EngineRegistryCounts,
    pub is_warmup_anchor: bool,
}

/// Commands whose outcome the soak observed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineSoakWorkload {
    pub conversation_selections: usize,
    pub completed_turns: usize,
    pub cancelled_turns: usize,
    pub completed_arenas: usize,
    pub cancelled_arenas: usize,
    pub branch_compactions: usize,
    /// Turns or Arena columns that were told to stop but did not end as cancelled.
    pub missed_cancellations: usize,
}

/// Pass/fail verdict for an [`EngineSoakReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineSoakEvaluation {
    pub registries_bounded: bool,
    pub tasks_bounded: bool,
    pub rss_within_budget: bool,
    pub cancellations_honored: bool,
    pub passed: bool,
    pub failure_reasons: Vec<String>,
}

/// JSON-serializable report returned by [`run_engine_soak`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSoakReport {
    pub hardware: HardwareInfo,
    pub config: EngineSoakConfig,
    pub elapsed_ms: f64,
    /// Last cycle executed; below `config.cycles` when a registry violation ended the run.
    pub cycles_run: usize,
    pub rss_growth_mib: f64,
    pub rss_growth_pct: f64,
    /// Growth in live engine tasks between the warmup anchor and the final sample.
    pub task_growth: usize,
    pub workload: EngineSoakWorkload,
    pub evaluation: EngineSoakEvaluation,
    pub trajectory: Vec<EngineSoakSample>,
}

/// Runs the engine-driven soak against two in-process mock SSE servers.
pub async fn run_engine_soak(config: &EngineSoakConfig) -> Result<EngineSoakReport> {
    config.validate()?;
    let fast = spawn_mock_server(MockServerConfig {
        seed: config.seed,
        ..MockServerConfig::ephemeral(
            config.mock_tps.max(100.0),
            config.mock_ttft_ms,
            config.tokens_per_stream.max(8),
        )
    })
    .await?;
    let slow = spawn_mock_server(MockServerConfig {
        seed: config.seed,
        ..MockServerConfig::ephemeral(
            SLOW_TOKENS_PER_SEC,
            config.mock_ttft_ms,
            SLOW_TOKENS_PER_RESPONSE,
        )
    })
    .await?;

    let result = run_against_servers(config, &fast, &slow).await;
    fast.shutdown().await;
    slow.shutdown().await;
    result
}

async fn run_against_servers(
    config: &EngineSoakConfig,
    fast: &MockServerHandle,
    slow: &MockServerHandle,
) -> Result<EngineSoakReport> {
    let temp_dir = TempDir::new().context("failed to create engine soak directory")?;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(
        Store::open(
            temp_dir.path().join("shale_engine_soak.sqlite"),
            secrets.clone(),
        )
        .context("failed to open engine soak store")?,
    );
    let fast_provider = register_provider(&store, "Engine Soak Fast", fast)?;
    let slow_provider = register_provider(&store, "Engine Soak Slow", slow)?;
    let mut conversations = Vec::with_capacity(CONVERSATION_POOL);
    for index in 0..CONVERSATION_POOL {
        let conversation = Conversation::new(format!("Engine Soak #{index:03}"));
        let conv_id = conversation.id;
        let mut tree = ConversationTree::new(conversation);
        let mut parent = None;
        for turn in 0..3 {
            let user = tree
                .insert_message(Message::user(
                    conv_id,
                    parent,
                    format!("Seed prompt {index}:{turn}"),
                ))
                .context("insert soak seed user message")?;
            let reply = tree
                .insert_message(Message::assistant(
                    conv_id,
                    Some(user),
                    ProviderKind::OpenAiCompatible,
                    MOCK_ARENA_MODELS[0].0,
                    format!("Seed reply {index}:{turn}"),
                    MessageStatus::Complete,
                ))
                .context("insert soak seed assistant message")?;
            parent = Some(reply);
        }
        conversations.push(conv_id);
        store.save_tree(&tree)?;
    }

    // A dedicated runtime keeps mock server tasks out of the engine's live task count.
    let (handle, events) = ShaleEngine::spawn_dedicated(
        store,
        secrets,
        EngineConfig {
            auto_detect_local: false,
            stream_persist_interval: Duration::from_millis(50),
            ..EngineConfig::default()
        },
    )
    .context("failed to start ShaleEngine")?;
    let mut driver = EngineDriver {
        handle,
        events,
        fast_provider,
        slow_provider,
        workload: EngineSoakWorkload::default(),
    };

    let result = drive_cycles(config, &conversations, &mut driver).await;
    driver.handle.shutdown_and_wait().await;
    result
}

fn register_provider(
    store: &Store,
    display_name: &str,
    server: &MockServerHandle,
) -> Result<ProviderId> {
    let provider = ProviderConfig {
        id: ProviderId::new(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: display_name.to_owned(),
        base_url: server.base_url_v1(),
        enabled: true,
        keychain_account: String::new(),
    };
    store
        .upsert_provider_config(&provider)
        .with_context(|| format!("failed to register `{display_name}`"))?;
    Ok(provider.id)
}

async fn drive_cycles(
    config: &EngineSoakConfig,
    conversations: &[ConversationId],
    driver: &mut EngineDriver,
) -> Result<EngineSoakReport> {
    let started = Instant::now();
    let sample_interval = config.sample_interval.max(1);
    let cancel_interval = config.cancel_interval.max(1);
    let arena_interval = config.arena_interval.max(1);
    let compact_interval = config.compact_interval.max(1);

    let mut next_turn = 0usize;
    let mut trajectory: Vec<EngineSoakSample> = Vec::new();
    let mut warmup: Option<EngineSoakSample> = None;
    let mut violation = None;

    for cycle in 1..=config.cycles {
        for turn in 0..TURNS_PER_CYCLE {
            let conversation_id = conversations[next_turn % conversations.len()];
            next_turn += 1;
            let stop_mid_stream = turn == 0 && cycle.is_multiple_of(cancel_interval);
            driver
                .select_conversation(conversation_id)
                .await
                .with_context(|| format!("engine soak cycle {cycle}: SelectConversation"))?;
            driver
                .chat_turn(conversation_id, cycle, stop_mid_stream)
                .await
                .with_context(|| format!("engine soak cycle {cycle}: SendMessage"))?;
            if turn == 0 && cycle.is_multiple_of(compact_interval) {
                driver
                    .compact_branch(conversation_id)
                    .await
                    .with_context(|| format!("engine soak cycle {cycle}: CompactBranch"))?;
            }
        }
        if cycle.is_multiple_of(arena_interval) {
            let stop_mid_stream = (cycle / arena_interval).is_multiple_of(2);
            driver
                .arena_run(cycle, stop_mid_stream)
                .await
                .with_context(|| format!("engine soak cycle {cycle}: RunArena"))?;
        }

        let is_warmup = cycle == config.warmup_cycles;
        let is_final = cycle == config.cycles;
        // Tail work of the last turn may still be finishing, so give the final sample time
        // to return to the baseline before calling the difference a leak.
        let task_ceiling = match &warmup {
            Some(anchor) if is_final => {
                Some(anchor.registries.alive_tasks + SOAK_MAX_ENGINE_TASK_GROWTH)
            }
            _ => None,
        };
        let registries = driver.settle(task_ceiling).await?;
        violation = registries
            .first_violation()
            .map(|reason| format!("cycle {cycle}: {reason}"));

        if violation.is_some() || is_warmup || is_final || cycle.is_multiple_of(sample_interval) {
            let sample = EngineSoakSample {
                cycle,
                elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
                rss_bytes: current_process_rss_bytes()
                    .context("failed to sample process RSS for engine soak")?,
                registries,
                is_warmup_anchor: is_warmup,
            };
            if is_warmup {
                warmup = Some(sample.clone());
            }
            trajectory.push(sample);
        }
        // A leaked in-flight entry never drains, so every later cycle would time out too.
        if violation.is_some() {
            break;
        }
    }

    let last = trajectory
        .last()
        .context("engine soak recorded no samples")?;
    // A run that ended before its anchor has no baseline; its violation already fails it.
    let baseline = warmup.as_ref().unwrap_or(last);
    let rss_growth_mib = (last.rss_bytes as f64 - baseline.rss_bytes as f64) / MIB;
    let rss_growth_pct = if baseline.rss_bytes > 0 {
        rss_growth_mib / bytes_to_mib(baseline.rss_bytes) * 100.0
    } else {
        0.0
    };
    let task_growth = last
        .registries
        .alive_tasks
        .saturating_sub(baseline.registries.alive_tasks);

    Ok(EngineSoakReport {
        hardware: HardwareInfo::detect(),
        config: config.clone(),
        elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
        cycles_run: last.cycle,
        rss_growth_mib,
        rss_growth_pct,
        task_growth,
        workload: driver.workload.clone(),
        evaluation: evaluate_engine_soak(
            config,
            violation,
            task_growth,
            rss_growth_mib,
            rss_growth_pct,
            driver.workload.missed_cancellations,
        ),
        trajectory,
    })
}

fn evaluate_engine_soak(
    config: &EngineSoakConfig,
    registry_violation: Option<String>,
    task_growth: usize,
    rss_growth_mib: f64,
    rss_growth_pct: f64,
    missed_cancellations: usize,
) -> EngineSoakEvaluation {
    let registries_bounded = registry_violation.is_none();
    let tasks_bounded = task_growth <= SOAK_MAX_ENGINE_TASK_GROWTH;
    let rss_within_budget =
        rss_growth_mib <= config.max_rss_growth_mib && rss_growth_pct <= config.max_rss_growth_pct;
    let cancellations_honored = missed_cancellations == 0;

    let mut failure_reasons: Vec<String> = registry_violation.into_iter().collect();
    if !tasks_bounded {
        failure_reasons.push(format!(
            "live engine tasks grew by {task_growth} after warmup (cap <= {SOAK_MAX_ENGINE_TASK_GROWTH})"
        ));
    }
    if !rss_within_budget {
        failure_reasons.push(format!(
            "post-warmup RSS grew by {rss_growth_mib:+.2} MiB ({rss_growth_pct:+.1}%), exceeding budget (<= {:.2} MiB and <= {:.1}%)",
            config.max_rss_growth_mib, config.max_rss_growth_pct
        ));
    }
    if !cancellations_honored {
        failure_reasons.push(format!(
            "{missed_cancellations} stopped turn(s) or Arena column(s) did not end as cancelled"
        ));
    }
    EngineSoakEvaluation {
        registries_bounded,
        tasks_bounded,
        rss_within_budget,
        cancellations_honored,
        passed: failure_reasons.is_empty(),
        failure_reasons,
    }
}

/// Sends commands to a running engine and waits for the events that complete them.
struct EngineDriver {
    handle: EngineHandle,
    events: shale_app::CoreEventReceiver,
    fast_provider: ProviderId,
    slow_provider: ProviderId,
    workload: EngineSoakWorkload,
}

impl EngineDriver {
    fn send(&self, command: AppCommand) -> Result<()> {
        self.handle
            .send(command)
            .map_err(|_| anyhow::anyhow!("engine command channel closed"))
    }

    /// Consumes events until `select` returns a value or an error.
    async fn wait_for<T>(
        &mut self,
        expected: &str,
        mut select: impl FnMut(CoreEvent) -> Option<Result<T>>,
    ) -> Result<T> {
        tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                let event = self
                    .events
                    .recv()
                    .await
                    .with_context(|| format!("engine stopped while waiting for {expected}"))?;
                if let Some(outcome) = select(event) {
                    return outcome;
                }
            }
        })
        .await
        .with_context(|| format!("timed out waiting for {expected}"))?
    }

    async fn select_conversation(&mut self, target: ConversationId) -> Result<()> {
        self.send(AppCommand::SelectConversation {
            conversation_id: target,
        })?;
        self.wait_for("ConversationLoaded", |event| match event {
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == target => {
                Some(Ok(()))
            }
            _ => None,
        })
        .await?;
        self.workload.conversation_selections += 1;
        Ok(())
    }

    async fn chat_turn(
        &mut self,
        target: ConversationId,
        cycle: usize,
        stop_mid_stream: bool,
    ) -> Result<()> {
        self.send(AppCommand::SendMessage {
            conversation_id: target,
            parent_id: None,
            content: format!("Engine soak cycle {cycle}: explain stream registry pruning."),
            attachments: Vec::new(),
            provider_id: Some(self.provider_for(stop_mid_stream)),
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[cycle % MOCK_ARENA_MODELS.len()]
                .0
                .to_owned(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })?;

        if stop_mid_stream {
            let streaming_message = self
                .wait_for("the first StreamDelta", |event| match event {
                    CoreEvent::StreamDelta {
                        conversation_id,
                        message_id,
                        ..
                    } if conversation_id == target => Some(Ok(message_id)),
                    CoreEvent::StreamError {
                        conversation_id,
                        error,
                        ..
                    } if conversation_id == target => {
                        Some(Err(anyhow::anyhow!("stream failed: {error}")))
                    }
                    _ => None,
                })
                .await?;
            self.send(AppCommand::StopGeneration {
                conversation_id: target,
                message_id: Some(streaming_message),
            })?;
        }

        let status = self
            .wait_for("StreamFinished", |event| match event {
                CoreEvent::StreamFinished {
                    conversation_id,
                    status,
                    ..
                } if conversation_id == target => Some(Ok(status)),
                CoreEvent::StreamError {
                    conversation_id,
                    error,
                    ..
                } if conversation_id == target => {
                    Some(Err(anyhow::anyhow!("stream failed: {error}")))
                }
                _ => None,
            })
            .await?;
        match (stop_mid_stream, status) {
            (true, MessageStatus::Cancelled) => self.workload.cancelled_turns += 1,
            (true, _) => self.workload.missed_cancellations += 1,
            (false, MessageStatus::Complete) => self.workload.completed_turns += 1,
            (false, other) => bail!("turn ended as {other:?} instead of Complete"),
        }
        Ok(())
    }

    async fn compact_branch(&mut self, target: ConversationId) -> Result<()> {
        self.send(AppCommand::CompactBranch {
            conversation_id: target,
            pivot_message_id: None,
            provider_id: Some(self.fast_provider),
            provider: ProviderKind::OpenAiCompatible,
            model_id: MOCK_ARENA_MODELS[0].0.to_owned(),
            params: ModelParams::default(),
        })?;
        self.wait_for("BranchCompacted", |event| match event {
            CoreEvent::BranchCompacted {
                conversation_id, ..
            } if conversation_id == target => Some(Ok(())),
            CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason,
            } if conversation_id == target => {
                Some(Err(anyhow::anyhow!("compaction failed: {reason}")))
            }
            _ => None,
        })
        .await?;
        self.workload.branch_compactions += 1;
        Ok(())
    }

    async fn arena_run(&mut self, cycle: usize, stop_mid_stream: bool) -> Result<()> {
        let provider_id = self.provider_for(stop_mid_stream);
        let targets: Vec<ArenaTarget> = MOCK_ARENA_MODELS
            .iter()
            .map(|(model_id, ..)| {
                ArenaTarget::new(
                    ProviderKind::OpenAiCompatible,
                    *model_id,
                    ModelParams::default(),
                )
                .with_provider_id(provider_id)
            })
            .collect();
        let column_count = targets.len();
        self.send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
            prompt: format!("Engine soak cycle {cycle}: compare eviction strategies."),
            targets,
        })?;
        let arena = self
            .wait_for("ArenaStarted", |event| match event {
                CoreEvent::ArenaStarted { session, .. } => Some(Ok(session.id)),
                _ => None,
            })
            .await?;

        if stop_mid_stream {
            self.wait_for("the first ArenaDelta", |event| match event {
                CoreEvent::ArenaDelta { session_id, .. } if session_id == arena => Some(Ok(())),
                _ => None,
            })
            .await?;
            self.send(AppCommand::StopArena { session_id: arena })?;
        }

        let mut missed_columns = 0usize;
        for _ in 0..column_count {
            let status = self
                .wait_for("ArenaColumnFinished", |event| match event {
                    CoreEvent::ArenaColumnFinished {
                        session_id, status, ..
                    } if session_id == arena => Some(Ok(status)),
                    _ => None,
                })
                .await?;
            match (stop_mid_stream, status) {
                (true, MessageStatus::Cancelled) | (false, MessageStatus::Complete) => {}
                (true, _) => missed_columns += 1,
                (false, other) => bail!("Arena column ended as {other:?} instead of Complete"),
            }
        }
        self.workload.missed_cancellations += missed_columns;
        if !stop_mid_stream {
            self.workload.completed_arenas += 1;
        } else if missed_columns == 0 {
            self.workload.cancelled_arenas += 1;
        }
        Ok(())
    }

    const fn provider_for(&self, stop_mid_stream: bool) -> ProviderId {
        if stop_mid_stream {
            self.slow_provider
        } else {
            self.fast_provider
        }
    }

    /// Waits for in-flight registries to empty (and live tasks to drop to `task_ceiling`),
    /// then returns the counts. On timeout it returns what is left for the caller to judge.
    async fn settle(&mut self, task_ceiling: Option<usize>) -> Result<EngineRegistryCounts> {
        let deadline = Instant::now() + SETTLE_TIMEOUT;
        loop {
            // Keep the soak's own unbounded event backlog from counting as engine memory.
            while self.events.try_recv().is_ok() {}
            let snapshot = self
                .handle
                .registry_snapshot()
                .context("engine stopped during the soak")?;
            let settled = snapshot.is_quiescent()
                && task_ceiling.is_none_or(|ceiling| snapshot.alive_tasks <= ceiling);
            if settled || Instant::now() >= deadline {
                return Ok(snapshot.into());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// Serializes an [`EngineSoakReport`] as pretty-printed JSON.
pub fn format_engine_soak_json(report: &EngineSoakReport) -> Result<String> {
    serde_json::to_string_pretty(report).context("failed to serialize engine soak report")
}

/// Formats an [`EngineSoakReport`] as Markdown.
#[must_use]
pub fn format_engine_soak_markdown(report: &EngineSoakReport) -> String {
    let verdict = |passed: bool| if passed { "PASS" } else { "FAIL" };
    let evaluation = &report.evaluation;
    let workload = &report.workload;
    let mut md = String::with_capacity(4096);

    md.push_str("# Shale Engine Soak Leak Report\n\n");
    let _ = writeln!(
        md,
        "**Verdict:** **{}** ({} of {} cycles, warmup anchor @ cycle {}, elapsed {:.2} s, `{}` build on {} `{}`)\n",
        verdict(evaluation.passed),
        report.cycles_run,
        report.config.cycles,
        report.config.warmup_cycles,
        report.elapsed_ms / 1_000.0,
        report.hardware.build_profile,
        report.hardware.os,
        report.hardware.arch,
    );
    for reason in &evaluation.failure_reasons {
        let _ = writeln!(md, "- {reason}");
    }
    if !evaluation.failure_reasons.is_empty() {
        md.push('\n');
    }

    md.push_str(
        "## Budgets\n\n| Metric | Observed | Budget | Status |\n| --- | ---: | ---: | :---: |\n",
    );
    if let Some(last) = report.trajectory.last() {
        for (name, count, limit) in last.registries.with_limits() {
            let _ = writeln!(
                md,
                "| Engine {name} | {count} | <= {limit} | **{}** |",
                verdict(count <= limit)
            );
        }
    }
    let _ = writeln!(
        md,
        "| Post-warmup live task growth | {} | <= {SOAK_MAX_ENGINE_TASK_GROWTH} | **{}** |",
        report.task_growth,
        verdict(evaluation.tasks_bounded)
    );
    let _ = writeln!(
        md,
        "| Post-warmup RSS growth | {:+.2} MiB ({:+.1}%) | <= {:.2} MiB and <= {:.1}% | **{}** |",
        report.rss_growth_mib,
        report.rss_growth_pct,
        report.config.max_rss_growth_mib,
        report.config.max_rss_growth_pct,
        verdict(evaluation.rss_within_budget)
    );
    let _ = writeln!(
        md,
        "| Missed cancellations | {} | 0 | **{}** |\n",
        workload.missed_cancellations,
        verdict(evaluation.cancellations_honored)
    );

    md.push_str("## Workload\n\n| Command outcome | Count |\n| --- | ---: |\n");
    for (name, count) in [
        ("Conversations selected", workload.conversation_selections),
        ("Turns completed", workload.completed_turns),
        ("Turns stopped mid-stream", workload.cancelled_turns),
        ("Arena runs completed", workload.completed_arenas),
        ("Arena runs stopped mid-stream", workload.cancelled_arenas),
        ("Branches compacted", workload.branch_compactions),
    ] {
        let _ = writeln!(md, "| {name} | {count} |");
    }

    md.push_str("\n## Trajectory\n\n| Cycle | Elapsed (s) | RSS (MiB) | Terminal snapshots | Cached trees | Live tasks |\n| ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for sample in &report.trajectory {
        let _ = writeln!(
            md,
            "| {}{} | {:.2} | {:.2} | {} | {} | {} |",
            sample.cycle,
            if sample.is_warmup_anchor {
                " (warmup)"
            } else {
                ""
            },
            sample.elapsed_ms / 1_000.0,
            bytes_to_mib(sample.rss_bytes),
            sample.registries.terminal_snapshots,
            sample.registries.cached_trees,
            sample.registries.alive_tasks,
        );
    }
    md
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_requires_warmup_that_fills_every_capped_registry() {
        let mut config = EngineSoakConfig::default();
        assert!(config.validate().is_ok());

        config.warmup_cycles = MIN_ENGINE_SOAK_WARMUP - 1;
        assert!(config.validate().is_err());

        config.warmup_cycles = MIN_ENGINE_SOAK_WARMUP;
        config.cycles = MIN_ENGINE_SOAK_WARMUP;
        assert!(config.validate().is_err());

        config.cycles += 1;
        assert!(config.validate().is_ok());

        config.max_rss_growth_pct = f64::NAN;
        assert!(config.validate().is_err());
    }

    #[test]
    fn every_registry_is_flagged_one_entry_above_its_cap() {
        let at_cap = EngineRegistryCounts {
            terminal_snapshots: SOAK_MAX_ENGINE_TERMINAL_SNAPSHOTS,
            cached_trees: SOAK_MAX_ENGINE_CACHED_TREES,
            tree_versions: CONVERSATION_POOL,
            provider_clients: SOAK_MAX_ENGINE_PROVIDER_CLIENTS,
            http_clients: SOAK_MAX_ENGINE_HTTP_CLIENTS,
            cost_summaries: SOAK_MAX_ENGINE_COST_SUMMARIES,
            ..EngineRegistryCounts::default()
        };
        assert_eq!(at_cap.first_violation(), None);

        type Leak = fn(&mut EngineRegistryCounts);
        let leaks: [(&str, Leak); 12] = [
            ("active streams", |c| c.active_streams += 1),
            ("command lanes", |c| c.command_lanes += 1),
            ("provider resolutions", |c| c.provider_resolutions += 1),
            ("active arenas", |c| c.active_arenas += 1),
            ("active compactions", |c| c.active_compactions += 1),
            ("background tasks", |c| c.background_tasks += 1),
            ("terminal snapshots", |c| c.terminal_snapshots += 1),
            ("cached trees", |c| c.cached_trees += 1),
            ("tree versions", |c| c.tree_versions += 1),
            ("provider clients", |c| c.provider_clients += 1),
            ("HTTP clients", |c| c.http_clients += 1),
            ("cost summaries", |c| c.cost_summaries += 1),
        ];
        for (name, leak) in leaks {
            let mut leaked = at_cap;
            leak(&mut leaked);
            let reason = leaked.first_violation().expect("leak must be flagged");
            assert!(reason.contains(name), "expected `{name}` in: {reason}");
        }
    }

    #[test]
    fn evaluation_reports_each_failed_check() {
        let config = EngineSoakConfig::default();
        let healthy = evaluate_engine_soak(&config, None, SOAK_MAX_ENGINE_TASK_GROWTH, 1.0, 1.0, 0);
        assert!(healthy.passed, "{:?}", healthy.failure_reasons);

        let leaking = evaluate_engine_soak(
            &config,
            Some("cycle 40: leaked".to_owned()),
            SOAK_MAX_ENGINE_TASK_GROWTH + 1,
            config.max_rss_growth_mib + 1.0,
            1.0,
            2,
        );
        assert!(!leaking.passed);
        assert!(!leaking.registries_bounded);
        assert!(!leaking.tasks_bounded);
        assert!(!leaking.rss_within_budget);
        assert!(!leaking.cancellations_honored);
        assert_eq!(leaking.failure_reasons.len(), 4);
    }
}
