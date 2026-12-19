//! Asynchronous background engine decoupling GPUI UI views from all I/O.
//!
//! [`ShaleEngine`] owns the SQLite [`Store`], OS keychain [`SecretStore`],
//! [`McpManager`], active LLM stream [`CancellationToken`]s, and active Arena
//! sessions on a dedicated Tokio multi-thread runtime. The UI communicates
//! exclusively via [`AppCommand`] and [`CoreEvent`] channels.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Utc};
use futures::StreamExt as _;
use serde_json::Value;
use shale_core::mcp::{parse_scoped_tool_key, scoped_tool_key};
use shale_core::{
    AppCommand, AppPreferences, ArenaColumn, ArenaSession, ArenaSessionId, ArenaTarget,
    AssistantPreset, Attachment, AutoTitleMode, Conversation, ConversationId, ConversationTree,
    CoreEvent, CostPeriod, CostSummary, DiscoveredRuntimeSummary, ExportFormat,
    FALLBACK_CONVERSATION_TITLE, Folder, FolderId, ImportSummary, KnowledgeCitation,
    KnowledgeFolderSummary, MAX_ARENA_COLUMNS, McpServerConfig, McpTransport, Message, MessageId,
    MessageStatus, ModelInfo, ModelParams, NotificationLevel, PresetId, PromptImportMode,
    PromptLibrary, PromptTemplate, ProviderConfig, ProviderId, ProviderKind, ResponseLatency, Role,
    SecretKey, SecretStore, SpendGuardrail, SpendScope, SpendStatus, TokenUsage, ToolApprovalState,
    ToolCallOutput, ToolCallRecord, UpdateCheckStatus, build_compaction_prompt,
    builtin_model_catalog, estimate_context_usage, estimate_cost_for_model, import_zed_theme_json,
};
use shale_mcp::{DEFAULT_CALL_TIMEOUT, McpManager, ToolOutputBudget, apply_tool_output_budget};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, DEFAULT_COALESCE_WINDOW, FinishReason,
    HttpClientPool, LocalRuntimeTarget, MAX_CONFIG_IMPORT_BYTES, OpenAiEmbeddingClient,
    ProviderError, UpdateChecker, UpdateStatus, build_provider_with_pool, coalesce_stream,
    detect_and_import_external_config, detect_local_servers, discover_local_runtimes,
    discover_local_runtimes_at, find_provider_preset, find_provider_preset_by_url,
    read_api_key_from_env, sha256,
};
use shale_store::import_chatgpt::import_chatgpt_export_with_progress_cancellable;
use shale_store::{
    ImportOptions, KnowledgeEmbedder, MemorySecretStore, Store, default_secret_store,
    export_conversation_json, export_conversation_markdown, format_cited_context,
    write_private_file_atomic,
};
use tokio::runtime::{Builder as RuntimeBuilder, Handle as RuntimeHandle, Runtime};
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::cli::APP_VERSION;
use crate::rss::sample_process_rss_bytes;

/// Capacity of the multi-window [`CoreEvent`] broadcast fan-out channel.
const EVENT_BROADCAST_CAPACITY: usize = 2048;

/// Default interval between intermediate SQLite checkpoints while streaming.
pub const DEFAULT_STREAM_PERSIST_INTERVAL: Duration = Duration::from_millis(500);

/// Default maximum number of consecutive MCP tool-calling rounds per turn.
pub const DEFAULT_MAX_TOOL_ROUNDS: usize = 10;

/// Default interval for background process RSS sampling.
pub const DEFAULT_RSS_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Bounded timeout when draining a superseded or cancelled stream before mutating SQLite.
const STREAM_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum number of recently finished stream snapshots retained for load-tree overlay.
const MAX_TERMINAL_SNAPSHOTS: usize = 64;

/// Maximum number of conversation trees retained in the in-memory LRU cache.
const MAX_CACHED_TREES: usize = 8;

/// Maximum number of deleted-conversation tombstones retained to suppress stale
/// in-flight events without unbounded growth across multi-day sessions.
const MAX_DELETED_CONVERSATION_TOMBSTONES: usize = 512;

/// Maximum number of manually-renamed conversation IDs cached in memory as a
/// fast-path guard against auto-titling without unbounded growth across
/// multi-day sessions. Durable manual-title intent is persisted in SQLite
/// (`conversations.title_manually_set`) so FIFO eviction never allows
/// auto-titling to overwrite a user-chosen title.
const MAX_MANUALLY_RENAMED_CONVERSATIONS: usize = 1024;

/// Maximum retained bucket capacity for `KeyedLaneMap::queues` once idle/empty.
const MAX_IDLE_LANE_CAPACITY: usize = 64;

/// Maximum retained bucket capacity for `ProviderClientCache` maps once invalidated.
const MAX_IDLE_PROVIDER_CACHE_CAPACITY: usize = 32;

/// Maximum retained bucket capacity for `active_arenas` once idle/empty.
const MAX_IDLE_ARENA_CAPACITY: usize = 16;

/// Key in `app_settings` storing the active assistant preset id.
const ACTIVE_PRESET_SETTING_KEY: &str = "ui.active_preset_id";

/// Key in `app_settings` storing user-imported Zed themes.
const IMPORTED_THEMES_SETTING_KEY: &str = "ui.imported_themes_json";

/// Key in `app_settings` storing versioned user workspace preferences.
const PREFERENCES_SETTING_KEY: &str = "ui.preferences.v1";

/// Maximum number of knowledge passages retrieved per RAG-enabled turn.
const DEFAULT_KNOWLEDGE_TOP_K: usize = 6;

/// Maximum character budget for formatted local knowledge citations injected into system context.
const DEFAULT_KNOWLEDGE_CONTEXT_CHARS: usize = 8_000;

/// Shown when a tool call is cut off by the output token limit and is not run.
const TRUNCATED_TOOL_CALL_REASON: &str = "The model output was cut off by the token limit before the tool call finished. The tool was not executed.";

/// Shown when tool arguments are not a JSON object and the call is not run.
const INVALID_TOOL_ARGUMENTS_REASON: &str =
    "Tool call arguments were incomplete or not a JSON object. The tool was not executed.";

/// Shown when a content filter aborted the turn before tool calls can be trusted.
const FILTERED_TOOL_CALL_REASON: &str =
    "The model output was stopped by a content filter. The tool was not executed.";

/// Per-probe timeout for concurrent local runtime discovery.
const DEFAULT_LOCAL_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(1_200);

/// Runtime tuning knobs for [`ShaleEngine`].
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Probe local Ollama (`:11434`) and LM Studio (`:1234`) at startup.
    pub auto_detect_local: bool,
    /// Interval for periodic SQLite writes during long streaming responses.
    pub stream_persist_interval: Duration,
    /// Maximum number of consecutive MCP tool-call rounds in one turn.
    pub max_tool_rounds: usize,
    /// Coalescing window for streaming text/reasoning deltas (default 8 ms).
    pub coalesce_window: Duration,
    /// Interval for sampling process RSS off the UI thread.
    pub rss_poll_interval: Duration,
    /// Optional release endpoint override (used in tests against local loopback mock servers).
    /// When `None`, manual update checks target `DEFAULT_GITHUB_RELEASE_URL`.
    pub update_endpoint_override: Option<String>,
    /// Optional custom local runtime discovery targets (used in tests against loopback servers).
    pub local_discovery_targets: Option<Vec<LocalRuntimeTarget>>,
    /// Optional default export directory override for bare relative export filenames.
    pub export_dir_override: Option<PathBuf>,
    /// Start in lightweight Quick Ask mode, skipping initial conversation tree
    /// loading and persisted MCP server connections during bootstrap.
    pub quick_ask_mode: bool,
    /// Optional explicit byte budget for tool outputs sent back to the model.
    /// When `None`, derived from the active model's context window (falling back
    /// to [`ToolOutputBudget::default`]).
    pub tool_output_budget: Option<ToolOutputBudget>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            auto_detect_local: true,
            stream_persist_interval: DEFAULT_STREAM_PERSIST_INTERVAL,
            max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
            coalesce_window: DEFAULT_COALESCE_WINDOW,
            rss_poll_interval: DEFAULT_RSS_POLL_INTERVAL,
            update_endpoint_override: None,
            local_discovery_targets: None,
            export_dir_override: None,
            quick_ask_mode: false,
            tool_output_budget: None,
        }
    }
}

impl EngineConfig {
    /// Sets a custom release API endpoint for manual `CheckForUpdates` commands.
    #[must_use]
    pub fn with_update_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.update_endpoint_override = Some(endpoint.into());
        self
    }

    /// Sets custom loopback targets for `DiscoverLocalRuntimes` commands.
    #[must_use]
    pub fn with_local_discovery_targets(mut self, targets: Vec<LocalRuntimeTarget>) -> Self {
        self.local_discovery_targets = Some(targets);
        self
    }

    /// Sets an explicit base directory used when resolving relative export filenames.
    #[must_use]
    pub fn with_export_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.export_dir_override = Some(dir.into());
        self
    }

    /// Configures whether bootstrap runs in lightweight Quick Ask mode.
    #[must_use]
    pub fn with_quick_ask_mode(mut self, enabled: bool) -> Self {
        self.quick_ask_mode = enabled;
        self
    }

    /// Overrides the per-call and total byte budget for tool outputs sent back
    /// to the model across a turn/conversation.
    #[must_use]
    pub fn with_tool_output_budget(mut self, budget: ToolOutputBudget) -> Self {
        self.tool_output_budget = Some(budget);
        self
    }
}

/// Resolves the platform OS keychain [`SecretStore`], falling back cleanly to
/// an in-memory store on headless hosts where no keychain service is running.
#[must_use]
pub fn resolve_secret_store() -> (Arc<dyn SecretStore>, bool) {
    match default_secret_store() {
        Ok(store) => (store, true),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "OS keychain unavailable; falling back to volatile in-memory secret store"
            );
            (Arc::new(MemorySecretStore::new()), false)
        }
    }
}

/// Handle held by the UI (or tests) to dispatch [`AppCommand`]s to [`ShaleEngine`].
pub struct EngineHandle {
    cmd_tx: mpsc::UnboundedSender<AppCommand>,
    event_broadcast_tx: broadcast::Sender<CoreEvent>,
    rss_bytes: Arc<AtomicU64>,
    active_arena_count: Arc<AtomicUsize>,
    active_background_task_count: Arc<AtomicUsize>,
    shutdown_token: CancellationToken,
    engine_loop_handle: Option<tokio::task::JoinHandle<()>>,
    runtime: Option<Runtime>,
}

impl EngineHandle {
    /// Enqueues a command for off-thread execution. Never blocks.
    pub fn send(&self, cmd: AppCommand) -> Result<(), Box<mpsc::error::SendError<AppCommand>>> {
        self.cmd_tx.send(cmd).map_err(Box::new)
    }

    /// Clones the underlying unbounded command sender (for GPUI view callbacks).
    #[must_use]
    pub fn command_sender(&self) -> mpsc::UnboundedSender<AppCommand> {
        self.cmd_tx.clone()
    }

    /// Subscribes an additional consumer (such as a secondary GPUI window) to the
    /// shared [`CoreEvent`] broadcast stream without duplicating engine tasks.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<CoreEvent> {
        self.event_broadcast_tx.subscribe()
    }

    /// Clones the [`CoreEvent`] broadcast sender so multi-window coordinators can
    /// subscribe newly spawned windows dynamically.
    #[must_use]
    pub fn event_broadcaster(&self) -> broadcast::Sender<CoreEvent> {
        self.event_broadcast_tx.clone()
    }

    /// Returns a shared atomic holding the latest sampled process RSS in bytes.
    #[must_use]
    pub fn rss_bytes_atomic(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.rss_bytes)
    }

    /// Latest sampled process resident set size in bytes (`0` if unavailable).
    #[must_use]
    pub fn rss_bytes(&self) -> u64 {
        self.rss_bytes.load(Ordering::Relaxed)
    }

    /// Latest sampled process resident set size in MiB.
    #[must_use]
    pub fn rss_mb(&self) -> f64 {
        self.rss_bytes() as f64 / (1024.0 * 1024.0)
    }

    /// Returns the number of currently active Arena runs tracked in memory.
    #[must_use]
    pub fn active_arena_count(&self) -> usize {
        self.active_arena_count.load(Ordering::SeqCst)
    }

    /// Returns the number of currently tracked background tasks (import, export,
    /// model refresh, cost summary) running in the engine.
    #[must_use]
    pub fn active_background_task_count(&self) -> usize {
        self.active_background_task_count.load(Ordering::SeqCst)
    }

    fn drain_and_shutdown_runtime(
        rt: Runtime,
        engine_loop_handle: Option<tokio::task::JoinHandle<()>>,
    ) {
        if let Some(handle) = engine_loop_handle {
            match rt
                .block_on(async move { tokio::time::timeout(Duration::from_secs(2), handle).await })
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::warn!(
                        error = %err,
                        "engine loop task exited with join error during shutdown"
                    );
                }
                Err(_) => {
                    tracing::warn!("timed out waiting for engine loop teardown during shutdown");
                }
            }
        }
        rt.shutdown_timeout(Duration::from_secs(2));
    }

    /// Cancels active work and shuts down background tasks cleanly.
    pub fn shutdown(mut self) {
        self.shutdown_token.cancel();
        if let Some(rt) = self.runtime.take() {
            let handle = self.engine_loop_handle.take();
            if tokio::runtime::Handle::try_current().is_ok() {
                if let Ok(join) = std::thread::Builder::new()
                    .name("shale-engine-shutdown".into())
                    .spawn(move || Self::drain_and_shutdown_runtime(rt, handle))
                    && join.join().is_err()
                {
                    tracing::warn!("dedicated runtime shutdown thread panicked");
                }
            } else {
                Self::drain_and_shutdown_runtime(rt, handle);
            }
        }
    }

    /// Cancels active work and awaits clean engine teardown (including tracked
    /// background tasks, active streams, arenas, and MCP transports).
    pub async fn shutdown_and_wait(mut self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.engine_loop_handle.take()
            && let Err(err) = handle.await
        {
            tracing::warn!(error = %err, "engine loop task exited with join error during shutdown");
        }
        if let Some(rt) = self.runtime.take() {
            if tokio::runtime::Handle::try_current().is_ok() {
                if let Err(err) =
                    tokio::task::spawn_blocking(move || rt.shutdown_timeout(Duration::from_secs(2)))
                        .await
                {
                    tracing::warn!(
                        error = %err,
                        "dedicated runtime shutdown task exited with join error"
                    );
                }
            } else {
                rt.shutdown_timeout(Duration::from_secs(2));
            }
        }
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
        if let Some(rt) = self.runtime.take() {
            let handle = self.engine_loop_handle.take();
            if tokio::runtime::Handle::try_current().is_ok() {
                let _ = std::thread::Builder::new()
                    .name("shale-engine-shutdown".into())
                    .spawn(move || Self::drain_and_shutdown_runtime(rt, handle));
            } else {
                Self::drain_and_shutdown_runtime(rt, handle);
            }
        }
    }
}

/// Serialization key for non-blocking off-loop command lanes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LaneKey {
    Conversation(ConversationId),
    Folders,
    Providers,
    Secrets,
    Presets,
    Preferences,
    Knowledge,
    Mcp,
    Themes,
    Arena,
}

type BoxedTask = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Lightweight keyed FIFO task executor keeping `run_engine_loop` strictly non-blocking
/// while preserving per-conversation and per-subsystem command ordering.
///
/// Each lane entry in `queues` is reclaimed immediately once its FIFO drains (or on
/// cancellation/panic via `WorkerGuard::drop`), and excess backing table capacity is
/// shrunk once idle so multi-day sessions cannot accumulate unbounded per-conversation
/// state.
struct KeyedLaneMap {
    queues: Mutex<HashMap<LaneKey, VecDeque<BoxedTask>>>,
}

impl KeyedLaneMap {
    fn new() -> Self {
        Self {
            queues: Mutex::new(HashMap::new()),
        }
    }

    fn reclaim_lane_locked(queues: &mut HashMap<LaneKey, VecDeque<BoxedTask>>, key: &LaneKey) {
        queues.remove(key);
        if queues.is_empty() && queues.capacity() > MAX_IDLE_LANE_CAPACITY {
            queues.shrink_to(MAX_IDLE_LANE_CAPACITY);
        }
    }

    #[cfg(test)]
    fn active_lane_count(&self) -> usize {
        self.queues.lock().map(|q| q.len()).unwrap_or(0)
    }

    #[cfg(test)]
    fn queue_capacity(&self) -> usize {
        self.queues.lock().map(|q| q.capacity()).unwrap_or(0)
    }

    fn enqueue<F>(self: &Arc<Self>, key: LaneKey, shutdown: &CancellationToken, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if shutdown.is_cancelled() {
            return;
        }
        let task: BoxedTask = Box::pin(fut);
        let should_spawn = {
            let Ok(mut queues) = self.queues.lock() else {
                tracing::error!("command lane mutex poisoned");
                return;
            };
            if shutdown.is_cancelled() {
                Self::reclaim_lane_locked(&mut queues, &key);
                return;
            }
            if let Some(queue) = queues.get_mut(&key) {
                queue.push_back(task);
                false
            } else {
                let mut queue = VecDeque::new();
                queue.push_back(task);
                queues.insert(key, queue);
                true
            }
        };

        if should_spawn {
            Self::spawn_worker(Arc::clone(self), key, shutdown.clone());
        }
    }

    fn spawn_worker(lanes: Arc<Self>, key: LaneKey, shutdown: CancellationToken) {
        tokio::spawn(async move {
            struct WorkerGuard {
                lanes: Arc<KeyedLaneMap>,
                key: LaneKey,
                shutdown: CancellationToken,
                completed: bool,
            }

            impl Drop for WorkerGuard {
                fn drop(&mut self) {
                    if self.completed {
                        return;
                    }
                    let has_more = {
                        let Ok(mut queues) = self.lanes.queues.lock() else {
                            return;
                        };
                        if self.shutdown.is_cancelled() {
                            KeyedLaneMap::reclaim_lane_locked(&mut queues, &self.key);
                            false
                        } else if queues.get(&self.key).is_some_and(|q| !q.is_empty()) {
                            true
                        } else {
                            KeyedLaneMap::reclaim_lane_locked(&mut queues, &self.key);
                            false
                        }
                    };
                    if has_more {
                        if tokio::runtime::Handle::try_current().is_ok() {
                            KeyedLaneMap::spawn_worker(
                                Arc::clone(&self.lanes),
                                self.key,
                                self.shutdown.clone(),
                            );
                        } else if let Ok(mut queues) = self.lanes.queues.lock() {
                            KeyedLaneMap::reclaim_lane_locked(&mut queues, &self.key);
                        }
                    }
                }
            }

            let mut guard = WorkerGuard {
                lanes: Arc::clone(&lanes),
                key,
                shutdown: shutdown.clone(),
                completed: false,
            };

            loop {
                let next_task = {
                    let Ok(mut queues) = lanes.queues.lock() else {
                        break;
                    };
                    if shutdown.is_cancelled() {
                        KeyedLaneMap::reclaim_lane_locked(&mut queues, &key);
                        break;
                    }
                    match queues.get_mut(&key).and_then(VecDeque::pop_front) {
                        Some(task) => Some(task),
                        None => {
                            KeyedLaneMap::reclaim_lane_locked(&mut queues, &key);
                            None
                        }
                    }
                };
                let Some(task) = next_task else {
                    break;
                };
                task.await;
            }

            guard.completed = true;
        });
    }
}

/// Bounded FIFO-evicting set of [`ConversationId`] entries used for long-lived
/// engine bookkeeping (`deleted_conversations`, `manually_renamed_conversations`)
/// so multi-day sessions cannot grow memory monotonically.
struct BoundedConversationSet {
    entries: HashMap<ConversationId, u64>,
    next_seq: u64,
    capacity: usize,
}

impl BoundedConversationSet {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            next_seq: 0,
            capacity: capacity.max(1),
        }
    }

    fn insert(&mut self, id: ConversationId) {
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        self.entries.insert(id, seq);
        if self.entries.len() > self.capacity
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, seq)| **seq)
                .map(|(cid, _)| *cid)
        {
            self.entries.remove(&oldest);
        }
    }

    fn remove(&mut self, id: &ConversationId) -> bool {
        self.entries.remove(id).is_some()
    }

    fn contains(&self, id: &ConversationId) -> bool {
        self.entries.contains_key(id)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Live in-memory state for an actively streaming assistant message.
struct ActiveStream {
    message_id: MessageId,
    cancel: CancellationToken,
    done_tx: watch::Sender<bool>,
    suppress_events: Arc<AtomicBool>,
    persist_lock: Arc<AsyncMutex<()>>,
    content: String,
    reasoning: Option<String>,
    tool_calls: Vec<ToolCallRecord>,
    persisted_content_len: usize,
    persisted_reasoning_len: usize,
}

/// Recently finished stream message kept briefly to overlay stale `load_tree` snapshots.
struct TerminalStreamSnapshot {
    seq: u64,
    message: Message,
}

/// Synchronized state for active conversation streams, recent terminal snapshots, and deletions.
struct StreamRegistry {
    active: HashMap<ConversationId, ActiveStream>,
    last_terminal: HashMap<ConversationId, TerminalStreamSnapshot>,
    deleted_conversations: BoundedConversationSet,
    next_terminal_seq: u64,
}

impl StreamRegistry {
    fn new() -> Self {
        Self {
            active: HashMap::new(),
            last_terminal: HashMap::new(),
            deleted_conversations: BoundedConversationSet::new(MAX_DELETED_CONVERSATION_TOMBSTONES),
            next_terminal_seq: 0,
        }
    }

    fn record_terminal(&mut self, conversation_id: ConversationId, message: Message) {
        self.next_terminal_seq = self.next_terminal_seq.saturating_add(1);
        let seq = self.next_terminal_seq;
        self.last_terminal
            .insert(conversation_id, TerminalStreamSnapshot { seq, message });
        if self.last_terminal.len() > MAX_TERMINAL_SNAPSHOTS
            && let Some(oldest_key) = self
                .last_terminal
                .iter()
                .min_by_key(|(_, snap)| snap.seq)
                .map(|(cid, _)| *cid)
        {
            self.last_terminal.remove(&oldest_key);
        }
    }
}

/// RAII cleanup guard ensuring every spawned stream task always clears its active
/// registry entry and notifies any waiting mutation/delete drainer even on early exit.
struct ActiveStreamGuard {
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    done_tx: watch::Sender<bool>,
}

impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        self.state
            .remove_active_stream(self.conversation_id, self.message_id);
        let _ = self.done_tx.send(true);
    }
}

struct SearchRequest {
    seq: u64,
    query: String,
    limit: usize,
}

/// Single-flight latest-wins coordinator for `AppCommand::SearchConversations`.
struct SearchCoordinator {
    latest_seq: AtomicU64,
    pending: Mutex<Option<SearchRequest>>,
    notify: Notify,
}

impl SearchCoordinator {
    fn new() -> Self {
        Self {
            latest_seq: AtomicU64::new(0),
            pending: Mutex::new(None),
            notify: Notify::new(),
        }
    }
}

/// Cache lookup key for a resolved provider client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ProviderCacheKey {
    ById(ProviderId),
    DefaultKind(ProviderKind),
}

struct CachedProviderEntry {
    config: ProviderConfig,
    key_fingerprint: Option<[u8; 32]>,
    client: Arc<dyn shale_providers::LlmProvider>,
}

/// In-memory cache of provider configurations and built [`LlmProvider`] clients,
/// invalidated on provider settings or credential mutations.
#[derive(Default)]
struct ProviderClientCache {
    generation: u64,
    configs: Option<Vec<ProviderConfig>>,
    entries: HashMap<ProviderCacheKey, CachedProviderEntry>,
    in_flight: HashMap<ProviderCacheKey, Arc<watch::Sender<bool>>>,
}

/// RAII cleanup guard that releases an in-flight provider resolution slot and
/// wakes any concurrent callers waiting on the same cache key.
struct InFlightGuard {
    state: Arc<EngineState>,
    key: ProviderCacheKey,
    tx: Arc<watch::Sender<bool>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut cache = self
            .state
            .provider_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache
            .in_flight
            .get(&self.key)
            .is_some_and(|existing| Arc::ptr_eq(existing, &self.tx))
        {
            cache.in_flight.remove(&self.key);
        }
        drop(cache);
        let _ = self.tx.send(true);
    }
}

/// Deduplication key for tracked background engine tasks that must be
/// single-flight per kind/target and cleanly cancelled on shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum BackgroundTaskKey {
    ImportChatGpt,
    ImportAuto,
    ExportConversation(ConversationId),
    ExportArtifact(u64),
    RefreshModels {
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
    },
    CostSummary,
}

/// Combined async + blocking cancellation handle for tracked background tasks.
#[derive(Clone)]
struct BackgroundTaskCancel {
    token: CancellationToken,
    flag: Arc<AtomicBool>,
}

impl BackgroundTaskCancel {
    fn new(parent: &CancellationToken) -> Self {
        Self {
            token: parent.child_token(),
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.token.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire) || self.token.is_cancelled()
    }

    fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }

    async fn cancelled(&self) {
        self.token.cancelled().await;
        self.flag.store(true, Ordering::SeqCst);
    }
}

struct TrackedBackgroundTask {
    generation: u64,
    cancel: BackgroundTaskCancel,
    handle: Option<tokio::task::JoinHandle<()>>,
}

struct BackgroundTaskRegistry {
    next_generation: u64,
    shutting_down: bool,
    tasks: HashMap<BackgroundTaskKey, TrackedBackgroundTask>,
    inflight_cost_period: Option<CostPeriod>,
    pending_cost_period: Option<CostPeriod>,
}

impl BackgroundTaskRegistry {
    fn new() -> Self {
        Self {
            next_generation: 0,
            shutting_down: false,
            tasks: HashMap::new(),
            inflight_cost_period: None,
            pending_cost_period: None,
        }
    }
}

struct CachedTreeEntry {
    tree: ConversationTree,
    last_used: u64,
}

/// Bounded LRU cache of open/recent [`ConversationTree`] instances owned by [`EngineState`].
///
/// Mutations on a conversation apply incrementally to both the cached tree and SQLite,
/// avoiding O(N) full-tree SQLite reads and JSON deserialization on send, branch switch,
/// edit-and-branch, regenerate, fork, export, and re-selection.
///
/// `global_epoch` is incremented on cross-lane global mutations (folder/preset deletion,
/// bulk imports) so an in-flight conversation task cannot re-insert a stale snapshot.
struct TreeCache {
    entries: HashMap<ConversationId, CachedTreeEntry>,
    next_seq: u64,
    global_epoch: u64,
    capacity: usize,
}

impl TreeCache {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::with_capacity(capacity),
            next_seq: 0,
            global_epoch: 0,
            capacity: capacity.max(1),
        }
    }

    fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.next_seq
    }

    fn epoch(&self) -> u64 {
        self.global_epoch
    }

    fn get_cloned(&mut self, id: ConversationId) -> Option<ConversationTree> {
        let seq = self.bump_seq();
        let entry = self.entries.get_mut(&id)?;
        entry.last_used = seq;
        Some(entry.tree.clone())
    }

    fn take(&mut self, id: ConversationId) -> (Option<ConversationTree>, u64) {
        let epoch = self.global_epoch;
        let tree = self.entries.remove(&id).map(|e| e.tree);
        (tree, epoch)
    }

    fn insert(&mut self, tree: ConversationTree) {
        let id = tree.conversation().id;
        let seq = self.bump_seq();
        self.entries.insert(
            id,
            CachedTreeEntry {
                tree,
                last_used: seq,
            },
        );
        while self.entries.len() > self.capacity {
            let Some(oldest_id) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(&cid, _)| cid)
            else {
                break;
            };
            self.entries.remove(&oldest_id);
        }
    }

    fn insert_if_fresh(&mut self, tree: ConversationTree, expected_epoch: u64) {
        if self.global_epoch == expected_epoch {
            self.insert(tree);
        }
    }

    fn remove(&mut self, id: ConversationId) {
        self.entries.remove(&id);
    }

    fn clear(&mut self) {
        self.global_epoch = self.global_epoch.saturating_add(1);
        self.entries.clear();
    }

    fn update_conversation(&mut self, conv: &Conversation) {
        if let Some(entry) = self.entries.get_mut(&conv.id) {
            *entry.tree.conversation_mut() = conv.clone();
        }
    }

    fn update_message(&mut self, conversation_id: ConversationId, msg: &Message) {
        if let Some(entry) = self.entries.get_mut(&conversation_id)
            && let Some(slot) = entry.tree.get_mut(msg.id)
        {
            *slot = msg.clone();
        }
    }

    fn append_message_content(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        content_delta: &str,
        reasoning_delta: Option<&str>,
    ) {
        if let Some(entry) = self.entries.get_mut(&conversation_id)
            && let Some(slot) = entry.tree.get_mut(message_id)
        {
            if !content_delta.is_empty() {
                slot.content.push_str(content_delta);
            }
            if let Some(delta) = reasoning_delta
                && !delta.is_empty()
            {
                slot.reasoning
                    .get_or_insert_with(String::new)
                    .push_str(delta);
            }
        }
    }

    fn update_message_tool_calls(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_calls: &[ToolCallRecord],
    ) {
        if let Some(entry) = self.entries.get_mut(&conversation_id)
            && let Some(slot) = entry.tree.get_mut(message_id)
        {
            slot.tool_calls = tool_calls.to_vec();
        }
    }

    fn clear_folder(&mut self, folder_id: FolderId) {
        self.global_epoch = self.global_epoch.saturating_add(1);
        for entry in self.entries.values_mut() {
            if entry.tree.conversation().folder_id == Some(folder_id) {
                entry.tree.conversation_mut().folder_id = None;
            }
        }
    }

    fn clear_preset(&mut self, preset_id: PresetId) {
        self.global_epoch = self.global_epoch.saturating_add(1);
        for entry in self.entries.values_mut() {
            if entry.tree.conversation().preset_id == Some(preset_id) {
                entry.tree.conversation_mut().preset_id = None;
            }
        }
    }
}

/// RAII cleanup guard ensuring a tracked background task removes its registry
/// slot on normal completion, cancellation, or panic.
struct BackgroundTaskGuard {
    state: Arc<EngineState>,
    key: BackgroundTaskKey,
    generation: u64,
}

impl Drop for BackgroundTaskGuard {
    fn drop(&mut self) {
        self.state.finish_background_task(self.key, self.generation);
    }
}
/// Shared internal state owned by the background Tokio engine loop.
struct EngineState {
    store: Arc<Store>,
    secrets: Arc<dyn SecretStore>,
    mcp: Arc<McpManager>,
    event_tx: mpsc::UnboundedSender<CoreEvent>,
    event_broadcast_tx: broadcast::Sender<CoreEvent>,
    config: EngineConfig,
    shutdown: CancellationToken,
    /// Lock order invariant: whenever both `streams` and `tree_cache` are acquired,
    /// always lock `streams` before `tree_cache`.
    streams: Mutex<StreamRegistry>,
    tree_cache: Mutex<TreeCache>,
    lanes: Arc<KeyedLaneMap>,
    background_tasks: Mutex<BackgroundTaskRegistry>,
    active_background_task_count: Arc<AtomicUsize>,
    search: SearchCoordinator,
    selection_seq: AtomicU64,
    active_arenas: Mutex<HashMap<ArenaSessionId, ArenaRun>>,
    active_arena_count: Arc<AtomicUsize>,
    active_quick_ask: Mutex<Option<QuickAskRun>>,
    model_catalog: Mutex<HashMap<ProviderKind, Vec<ModelInfo>>>,
    model_catalog_by_provider: Mutex<HashMap<ProviderId, Vec<ModelInfo>>>,
    provider_cache: Mutex<ProviderClientCache>,
    http_client_pool: Arc<HttpClientPool>,
    saved_always_allow: Mutex<Vec<String>>,
    preferences: Mutex<AppPreferences>,
    manually_renamed_conversations: Mutex<BoundedConversationSet>,
    budget_alert_state: Mutex<BudgetAlertState>,
    active_cost_period: Mutex<CostPeriod>,
    cost_cache: Mutex<Option<CostSummaryCache>>,
    hotkey_daemon: Arc<Mutex<crate::hotkey::HotkeyDaemon>>,
    rss_bytes: Arc<AtomicU64>,
}

/// Per-month deduplication state for spend guardrail threshold crossings.
#[derive(Debug, Clone)]
struct BudgetAlertState {
    month_key: (i32, u32),
    last_notified_status: SpendStatus,
}

impl Default for BudgetAlertState {
    fn default() -> Self {
        let now = Utc::now();
        Self {
            month_key: (now.year(), now.month()),
            last_notified_status: SpendStatus::Ok,
        }
    }
}

/// Cached cost analytics snapshots maintained incrementally in memory so
/// completed/cancelled/deleted turns do not rescan the `messages` table.
struct CostSummaryCache {
    as_of: DateTime<Utc>,
    summaries: HashMap<CostPeriod, CostSummary>,
}

struct QuickAskRun {
    request_id: u64,
    cancel: CancellationToken,
}

/// RAII cleanup guard clearing `active_quick_ask` when a Quick Ask stream exits.
struct QuickAskGuard {
    state: Arc<EngineState>,
    request_id: u64,
}

impl Drop for QuickAskGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.state.active_quick_ask.lock()
            && slot
                .as_ref()
                .is_some_and(|run| run.request_id == self.request_id)
        {
            *slot = None;
        }
    }
}

struct ArenaRun {
    session: ArenaSession,
    cancel: CancellationToken,
    remaining_columns: usize,
    persist_lock: Arc<AsyncMutex<()>>,
}

/// RAII cleanup guard ensuring every spawned Arena column task always decrements
/// `remaining_columns` and removes the finished session from `active_arenas`.
struct ArenaColumnGuard {
    state: Arc<EngineState>,
    session_id: ArenaSessionId,
    finished: bool,
}

impl Drop for ArenaColumnGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.state.decrement_arena_column(self.session_id);
        }
    }
}

/// Background application engine wiring `shale-store`, `shale-providers`, and `shale-mcp`.
pub struct ShaleEngine;

impl ShaleEngine {
    /// Spawns the engine on a dedicated multi-thread Tokio runtime, returning
    /// `(EngineHandle, CoreEvent receiver)`.
    pub fn spawn_dedicated(
        store: Arc<Store>,
        secrets: Arc<dyn SecretStore>,
        config: EngineConfig,
    ) -> anyhow::Result<(EngineHandle, mpsc::UnboundedReceiver<CoreEvent>)> {
        let runtime = RuntimeBuilder::new_multi_thread()
            .worker_threads(4)
            .thread_name("shale-engine")
            .enable_all()
            .build()?;

        let (mut handle, event_rx) = Self::spawn_on(runtime.handle(), store, secrets, config);
        handle.runtime = Some(runtime);
        Ok((handle, event_rx))
    }

    /// Spawns the engine onto an existing Tokio runtime [`RuntimeHandle`]
    /// (ideal for async integration tests).
    #[must_use]
    pub fn spawn_on(
        rt: &RuntimeHandle,
        store: Arc<Store>,
        secrets: Arc<dyn SecretStore>,
        config: EngineConfig,
    ) -> (EngineHandle, mpsc::UnboundedReceiver<CoreEvent>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (event_broadcast_tx, _initial_broadcast_rx) =
            broadcast::channel(EVENT_BROADCAST_CAPACITY);
        let shutdown = CancellationToken::new();
        let rss_bytes = Arc::new(AtomicU64::new(sample_process_rss_bytes().unwrap_or(0)));
        let active_arena_count = Arc::new(AtomicUsize::new(0));
        let active_background_task_count = Arc::new(AtomicUsize::new(0));

        let startup_max_seq = match store.max_message_seq() {
            Ok(seq) => Some(seq),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to capture startup message seq cutoff; skipping crash recovery"
                );
                None
            }
        };

        let (hotkey_daemon, _hotkey_rx) = crate::hotkey::HotkeyDaemon::with_default_backend();
        let state = Arc::new(EngineState {
            store,
            secrets,
            mcp: Arc::new(McpManager::new()),
            event_tx,
            event_broadcast_tx: event_broadcast_tx.clone(),
            config,
            shutdown: shutdown.clone(),
            streams: Mutex::new(StreamRegistry::new()),
            tree_cache: Mutex::new(TreeCache::new(MAX_CACHED_TREES)),
            lanes: Arc::new(KeyedLaneMap::new()),
            background_tasks: Mutex::new(BackgroundTaskRegistry::new()),
            active_background_task_count: Arc::clone(&active_background_task_count),
            search: SearchCoordinator::new(),
            selection_seq: AtomicU64::new(0),
            active_arenas: Mutex::new(HashMap::new()),
            active_arena_count: Arc::clone(&active_arena_count),
            active_quick_ask: Mutex::new(None),
            model_catalog: Mutex::new(initial_model_catalog_map()),
            model_catalog_by_provider: Mutex::new(HashMap::new()),
            provider_cache: Mutex::new(ProviderClientCache::default()),
            http_client_pool: Arc::new(HttpClientPool::new()),
            saved_always_allow: Mutex::new(Vec::new()),
            preferences: Mutex::new(AppPreferences::default()),
            manually_renamed_conversations: Mutex::new(BoundedConversationSet::new(
                MAX_MANUALLY_RENAMED_CONVERSATIONS,
            )),
            budget_alert_state: Mutex::new(BudgetAlertState::default()),
            active_cost_period: Mutex::new(CostPeriod::Last30Days),
            cost_cache: Mutex::new(None),
            hotkey_daemon: Arc::new(Mutex::new(hotkey_daemon)),
            rss_bytes: Arc::clone(&rss_bytes),
        });

        // Background RSS sampler task (runs off UI thread).
        let rss_state = Arc::clone(&state);
        rt.spawn(async move {
            let mut ticker = tokio::time::interval(rss_state.config.rss_poll_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = rss_state.shutdown.cancelled() => break,
                    _ = ticker.tick() => {
                        if let Some(bytes) = sample_process_rss_bytes() {
                            rss_state.rss_bytes.store(bytes, Ordering::Relaxed);
                        }
                    }
                }
            }
        });

        // Dedicated single-flight latest-wins search worker (caps concurrent searches to 1).
        let search_state = Arc::clone(&state);
        rt.spawn(async move {
            run_search_worker(search_state).await;
        });

        // Main command loop + startup bootstrap.
        let loop_state = Arc::clone(&state);
        let engine_loop_handle = rt.spawn(async move {
            run_engine_loop(loop_state, cmd_rx, startup_max_seq).await;
        });

        let handle = EngineHandle {
            cmd_tx,
            event_broadcast_tx,
            rss_bytes,
            active_arena_count,
            active_background_task_count,
            shutdown_token: shutdown,
            engine_loop_handle: Some(engine_loop_handle),
            runtime: None,
        };
        (handle, event_rx)
    }
}

fn initial_model_catalog_map() -> HashMap<ProviderKind, Vec<ModelInfo>> {
    let mut map: HashMap<ProviderKind, Vec<ModelInfo>> = HashMap::new();
    for model in builtin_model_catalog() {
        map.entry(model.provider_kind).or_default().push(model);
    }
    map
}

fn upsert_tool_call_record(list: &mut Vec<ToolCallRecord>, record: ToolCallRecord) {
    if let Some(slot) = list.iter_mut().find(|existing| existing.id == record.id) {
        *slot = record;
    } else {
        list.push(record);
    }
}

fn reconcile_tree_in_progress_messages(
    store: &Store,
    tree: &mut ConversationTree,
) -> shale_store::StoreResult<()> {
    let stale_ids: Vec<MessageId> = tree
        .all_messages()
        .filter(|m| m.status.is_in_progress())
        .map(|m| m.id)
        .collect();
    for mid in stale_ids {
        store.update_message_status(mid, &MessageStatus::Cancelled)?;
        if let Some(msg) = tree.get_mut(mid) {
            msg.status = MessageStatus::Cancelled;
        }
    }
    Ok(())
}

impl EngineState {
    fn emit(&self, event: CoreEvent) {
        if self.event_broadcast_tx.receiver_count() > 0 {
            let _ = self.event_broadcast_tx.send(event.clone());
        }
        if !self.event_tx.is_closed() {
            let _ = self.event_tx.send(event);
        }
    }

    fn notify(
        &self,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.emit(CoreEvent::Notification {
            level,
            title: title.into(),
            message: message.into(),
        });
    }

    fn report_persistence_error(&self, context: &str, err: impl std::fmt::Display) {
        tracing::error!(context, error = %err, "SQLite persistence failed");
        self.notify(
            NotificationLevel::Error,
            "Storage Error",
            format!("{context}: {err}"),
        );
    }

    fn next_selection_seq(&self) -> u64 {
        self.selection_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn current_selection_seq(&self) -> u64 {
        self.selection_seq.load(Ordering::SeqCst)
    }

    fn enqueue_lane<F>(&self, key: LaneKey, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.lanes.enqueue(key, &self.shutdown, fut);
    }

    fn enqueue_conversation_task<F>(&self, conversation_id: ConversationId, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.enqueue_lane(LaneKey::Conversation(conversation_id), fut);
    }

    /// Spawns a tracked single-flight background task for `key`.
    ///
    /// Returns `false` without spawning if a task with the same `key` is
    /// already in flight or if the engine is shutting down.
    fn try_spawn_background_task<F, Fut>(
        self: &Arc<Self>,
        key: BackgroundTaskKey,
        make_fut: F,
    ) -> bool
    where
        F: FnOnce(BackgroundTaskCancel) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let Ok(mut reg) = self.background_tasks.lock() else {
            tracing::error!("background task registry mutex poisoned");
            return false;
        };
        if reg.shutting_down || self.shutdown.is_cancelled() {
            return false;
        }
        if reg.tasks.contains_key(&key) {
            return false;
        }

        let generation = reg.next_generation;
        reg.next_generation = reg.next_generation.wrapping_add(1);
        let cancel = BackgroundTaskCancel::new(&self.shutdown);
        let fut = make_fut(cancel.clone());
        let guard_state = Arc::clone(self);

        let handle = tokio::spawn(async move {
            let _guard = BackgroundTaskGuard {
                state: guard_state,
                key,
                generation,
            };
            fut.await;
        });

        reg.tasks.insert(
            key,
            TrackedBackgroundTask {
                generation,
                cancel,
                handle: Some(handle),
            },
        );
        self.active_background_task_count
            .store(reg.tasks.len(), Ordering::SeqCst);
        true
    }

    fn finish_background_task(&self, key: BackgroundTaskKey, generation: u64) {
        if let Ok(mut reg) = self.background_tasks.lock() {
            if reg
                .tasks
                .get(&key)
                .is_some_and(|entry| entry.generation == generation)
            {
                reg.tasks.remove(&key);
                if key == BackgroundTaskKey::CostSummary {
                    reg.inflight_cost_period = None;
                }
            }
            self.active_background_task_count
                .store(reg.tasks.len(), Ordering::SeqCst);
        }
    }

    /// Dispatches a tracked single-flight cost summary computation, deduplicating
    /// identical in-flight period requests and coalescing period switches to the
    /// latest requested period.
    fn dispatch_cost_summary(self: &Arc<Self>, period: CostPeriod) {
        if let Ok(mut active) = self.active_cost_period.lock() {
            *active = period;
        }
        let Ok(mut reg) = self.background_tasks.lock() else {
            tracing::error!("background task registry mutex poisoned");
            return;
        };
        if reg.shutting_down || self.shutdown.is_cancelled() {
            return;
        }
        if reg.tasks.contains_key(&BackgroundTaskKey::CostSummary) {
            if reg.inflight_cost_period != Some(period) {
                reg.pending_cost_period = Some(period);
            } else {
                reg.pending_cost_period = None;
            }
            return;
        }

        let generation = reg.next_generation;
        reg.next_generation = reg.next_generation.wrapping_add(1);
        reg.inflight_cost_period = Some(period);
        reg.pending_cost_period = None;

        let cancel = BackgroundTaskCancel::new(&self.shutdown);
        let task_cancel = cancel.clone();
        let state = Arc::clone(self);

        let handle = tokio::spawn(async move {
            let _guard = BackgroundTaskGuard {
                state: Arc::clone(&state),
                key: BackgroundTaskKey::CostSummary,
                generation,
            };
            let mut current_period = period;
            loop {
                state
                    .emit_cost_summary_for_period_cancellable(current_period, &task_cancel)
                    .await;

                let next_period = {
                    let Ok(mut reg) = state.background_tasks.lock() else {
                        break;
                    };
                    if reg.shutting_down || task_cancel.is_cancelled() {
                        reg.inflight_cost_period = None;
                        reg.pending_cost_period = None;
                        break;
                    }
                    match reg.pending_cost_period.take() {
                        Some(next) => {
                            reg.inflight_cost_period = Some(next);
                            Some(next)
                        }
                        None => {
                            reg.inflight_cost_period = None;
                            if reg
                                .tasks
                                .get(&BackgroundTaskKey::CostSummary)
                                .is_some_and(|entry| entry.generation == generation)
                            {
                                reg.tasks.remove(&BackgroundTaskKey::CostSummary);
                                state
                                    .active_background_task_count
                                    .store(reg.tasks.len(), Ordering::SeqCst);
                            }
                            None
                        }
                    }
                };

                match next_period {
                    Some(next) => current_period = next,
                    None => break,
                }
            }
        });

        reg.tasks.insert(
            BackgroundTaskKey::CostSummary,
            TrackedBackgroundTask {
                generation,
                cancel,
                handle: Some(handle),
            },
        );
        self.active_background_task_count
            .store(reg.tasks.len(), Ordering::SeqCst);
    }

    async fn cancel_and_drain_background_tasks(&self) {
        let handles: Vec<tokio::task::JoinHandle<()>> = {
            let Ok(mut reg) = self.background_tasks.lock() else {
                return;
            };
            reg.shutting_down = true;
            reg.inflight_cost_period = None;
            reg.pending_cost_period = None;
            let drained: Vec<_> = reg
                .tasks
                .drain()
                .filter_map(|(_, mut entry)| {
                    entry.cancel.cancel();
                    entry.handle.take()
                })
                .collect();
            self.active_background_task_count.store(0, Ordering::SeqCst);
            drained
        };

        for handle in handles {
            if let Err(err) = handle.await {
                tracing::warn!(error = %err, "background task exited with join error during shutdown");
            }
        }
    }

    fn enqueue_search(&self, query: String, limit: usize) {
        if let Ok(mut pending) = self.search.pending.lock() {
            let seq = self.search.latest_seq.fetch_add(1, Ordering::SeqCst) + 1;
            *pending = Some(SearchRequest { seq, query, limit });
        }
        self.search.notify.notify_one();
    }

    fn emit_search_result_if_latest(
        &self,
        seq: u64,
        query: String,
        hits: Vec<shale_core::SearchHit>,
        elapsed_ms: u64,
    ) {
        let Ok(_guard) = self.search.pending.lock() else {
            return;
        };
        if seq != self.search.latest_seq.load(Ordering::SeqCst) {
            return;
        }
        self.emit(CoreEvent::SearchResults {
            query,
            hits,
            elapsed_ms,
        });
    }

    fn notify_search_error_if_latest(&self, seq: u64, message: String) {
        let Ok(_guard) = self.search.pending.lock() else {
            return;
        };
        if seq != self.search.latest_seq.load(Ordering::SeqCst) {
            return;
        }
        self.notify(NotificationLevel::Error, "Search Failed", message);
    }

    fn sync_active_arena_count(&self, count: usize) {
        self.active_arena_count.store(count, Ordering::SeqCst);
    }

    fn cancel_arena_session(&self, session_id: ArenaSessionId) -> bool {
        let Ok(guard) = self.active_arenas.lock() else {
            return false;
        };
        if let Some(run) = guard.get(&session_id)
            && !run.cancel.is_cancelled()
        {
            run.cancel.cancel();
            return true;
        }
        false
    }

    fn decrement_arena_column(&self, session_id: ArenaSessionId) {
        if let Ok(mut arenas) = self.active_arenas.lock() {
            let remove = if let Some(run) = arenas.get_mut(&session_id) {
                run.remaining_columns = run.remaining_columns.saturating_sub(1);
                run.remaining_columns == 0
            } else {
                false
            };
            if remove {
                arenas.remove(&session_id);
                if arenas.is_empty() && arenas.capacity() > MAX_IDLE_ARENA_CAPACITY {
                    arenas.shrink_to(MAX_IDLE_ARENA_CAPACITY);
                }
            }
            self.sync_active_arena_count(arenas.len());
        }
    }

    fn is_conversation_deleted(&self, conversation_id: ConversationId) -> bool {
        self.streams
            .lock()
            .ok()
            .is_some_and(|reg| reg.deleted_conversations.contains(&conversation_id))
    }

    fn clear_conversation_deleted(&self, conversation_id: ConversationId) {
        if let Ok(mut reg) = self.streams.lock() {
            reg.deleted_conversations.remove(&conversation_id);
        }
    }

    fn current_terminal_seq(&self) -> u64 {
        self.streams
            .lock()
            .ok()
            .map_or(0, |reg| reg.next_terminal_seq)
    }

    fn cancel_conversation_stream(
        &self,
        conversation_id: ConversationId,
        only_msg: Option<MessageId>,
    ) -> bool {
        if let Ok(reg) = self.streams.lock()
            && let Some(active) = reg.active.get(&conversation_id)
            && only_msg.is_none_or(|target| target == active.message_id)
        {
            active.cancel.cancel();
            return true;
        }
        false
    }

    async fn cancel_and_drain_conversation_stream(
        &self,
        conversation_id: ConversationId,
        only_msg: Option<MessageId>,
        mark_deleted: bool,
        cancel_reason: &str,
    ) {
        let waiter = {
            let Ok(mut reg) = self.streams.lock() else {
                return;
            };
            if mark_deleted {
                reg.deleted_conversations.insert(conversation_id);
                reg.last_terminal.remove(&conversation_id);
            }
            match reg.active.get(&conversation_id) {
                Some(active) if only_msg.is_none_or(|target| target == active.message_id) => {
                    if mark_deleted {
                        active.suppress_events.store(true, Ordering::SeqCst);
                    }
                    active.cancel.cancel();
                    Some((active.message_id, active.done_tx.subscribe()))
                }
                _ => None,
            }
        };

        self.mcp
            .cancel_pending_for_conversation(conversation_id, cancel_reason);

        if let Some((mid, mut done_rx)) = waiter {
            let drained =
                tokio::time::timeout(STREAM_DRAIN_TIMEOUT, done_rx.wait_for(|&done| done)).await;
            if drained.is_err() {
                tracing::warn!(
                    conversation_id = %conversation_id,
                    message_id = %mid,
                    "timed out waiting for superseded stream to finish draining"
                );
                self.remove_active_stream(conversation_id, mid);
            }
        }
    }

    fn register_conversation_stream(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        cancel: CancellationToken,
        done_tx: watch::Sender<bool>,
        suppress_events: Arc<AtomicBool>,
        persist_lock: Arc<AsyncMutex<()>>,
    ) {
        if let Ok(mut reg) = self.streams.lock() {
            reg.deleted_conversations.remove(&conversation_id);
            let entry = ActiveStream {
                message_id,
                cancel,
                done_tx,
                suppress_events,
                persist_lock,
                content: String::new(),
                reasoning: None,
                tool_calls: Vec::new(),
                persisted_content_len: 0,
                persisted_reasoning_len: 0,
            };
            if let Some(prev) = reg.active.insert(conversation_id, entry) {
                prev.cancel.cancel();
            }
        }
    }

    fn remove_active_stream(&self, conversation_id: ConversationId, message_id: MessageId) {
        if let Ok(mut reg) = self.streams.lock()
            && matches!(reg.active.get(&conversation_id), Some(active) if active.message_id == message_id)
        {
            reg.active.remove(&conversation_id);
        }
    }

    fn record_stream_delta_and_emit(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        text_delta: String,
        reasoning_delta: Option<String>,
    ) -> bool {
        let Ok(mut reg) = self.streams.lock() else {
            return false;
        };
        if reg.deleted_conversations.contains(&conversation_id) {
            return false;
        }
        if let Some(active) = reg.active.get_mut(&conversation_id)
            && active.message_id == message_id
        {
            if active.suppress_events.load(Ordering::SeqCst) {
                return false;
            }
            if !text_delta.is_empty() {
                active.content.push_str(&text_delta);
            }
            if let Some(ref r) = reasoning_delta
                && !r.is_empty()
            {
                active.reasoning.get_or_insert_with(String::new).push_str(r);
            }
        }
        self.emit(CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            reasoning_delta,
        });
        true
    }

    fn record_tool_call_and_emit(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call: ToolCallRecord,
        is_approval_request: bool,
    ) -> bool {
        let Ok(mut reg) = self.streams.lock() else {
            return false;
        };
        if reg.deleted_conversations.contains(&conversation_id) {
            return false;
        }
        if let Some(active) = reg.active.get_mut(&conversation_id)
            && active.message_id == message_id
        {
            if active.suppress_events.load(Ordering::SeqCst) {
                return false;
            }
            upsert_tool_call_record(&mut active.tool_calls, tool_call.clone());
        }
        if is_approval_request {
            self.emit(CoreEvent::ToolApprovalRequested {
                conversation_id,
                message_id,
                tool_call,
            });
        } else {
            self.emit(CoreEvent::ToolCallUpdated {
                conversation_id,
                message_id,
                tool_call,
            });
        }
        true
    }

    fn stream_persisted_lengths(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) -> Option<(usize, usize)> {
        let reg = self.streams.lock().ok()?;
        if reg.deleted_conversations.contains(&conversation_id) {
            return None;
        }
        let active = reg.active.get(&conversation_id)?;
        if active.message_id != message_id || active.suppress_events.load(Ordering::SeqCst) {
            return None;
        }
        Some((active.persisted_content_len, active.persisted_reasoning_len))
    }

    fn mark_stream_persisted(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        content_len: usize,
        reasoning_len: usize,
    ) {
        if let Ok(mut reg) = self.streams.lock()
            && let Some(active) = reg.active.get_mut(&conversation_id)
            && active.message_id == message_id
        {
            active.persisted_content_len = active.persisted_content_len.max(content_len);
            active.persisted_reasoning_len = active.persisted_reasoning_len.max(reasoning_len);
        }
    }

    async fn flush_dirty_active_streams(self: &Arc<Self>) {
        let candidates: Vec<(ConversationId, MessageId, Arc<AsyncMutex<()>>)> = {
            let Ok(reg) = self.streams.lock() else {
                return;
            };
            reg.active
                .iter()
                .filter_map(|(&cid, active)| {
                    if reg.deleted_conversations.contains(&cid)
                        || active.suppress_events.load(Ordering::SeqCst)
                    {
                        return None;
                    }
                    let reasoning_len = active.reasoning.as_deref().map_or(0, str::len);
                    let dirty = active.content.len() != active.persisted_content_len
                        || reasoning_len != active.persisted_reasoning_len;
                    dirty.then(|| (cid, active.message_id, Arc::clone(&active.persist_lock)))
                })
                .collect()
        };

        for (cid, mid, persist_lock) in candidates {
            let _persist_guard = persist_lock.lock().await;
            let delta = {
                let Ok(reg) = self.streams.lock() else {
                    return;
                };
                if reg.deleted_conversations.contains(&cid) {
                    continue;
                }
                reg.active.get(&cid).and_then(|active| {
                    if active.message_id != mid || active.suppress_events.load(Ordering::SeqCst) {
                        return None;
                    }
                    let content_len = active.content.len();
                    let reasoning_len = active.reasoning.as_deref().map_or(0, str::len);
                    if content_len <= active.persisted_content_len
                        && reasoning_len <= active.persisted_reasoning_len
                    {
                        return None;
                    }
                    let content_delta = active
                        .content
                        .get(active.persisted_content_len..)
                        .unwrap_or_default()
                        .to_owned();
                    let reasoning_delta = active
                        .reasoning
                        .as_deref()
                        .and_then(|r| r.get(active.persisted_reasoning_len..))
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    Some((content_delta, reasoning_delta, content_len, reasoning_len))
                })
            };

            let Some((content_delta, reasoning_delta, content_len, reasoning_len)) = delta else {
                continue;
            };

            let store = Arc::clone(&self.store);
            match tokio::task::spawn_blocking(move || {
                store.append_message_content(mid, &content_delta, reasoning_delta.as_deref())?;
                Ok::<_, shale_store::StoreError>((content_delta, reasoning_delta))
            })
            .await
            {
                Ok(Ok((content_delta, reasoning_delta))) => {
                    self.mark_stream_persisted(cid, mid, content_len, reasoning_len);
                    self.append_cached_message_content(
                        cid,
                        mid,
                        &content_delta,
                        reasoning_delta.as_deref(),
                    );
                }
                Ok(Err(shale_store::StoreError::NotFound { .. }))
                    if self.is_conversation_deleted(cid) => {}
                Ok(Err(err)) => {
                    self.report_persistence_error("Failed to flush buffered stream tokens", err);
                }
                Err(err) => {
                    self.report_persistence_error("Stream buffer flush task failed", err);
                }
            }
        }
    }

    fn overlay_live_stream_onto_tree(
        &self,
        conversation_id: ConversationId,
        tree: &mut ConversationTree,
    ) {
        let Ok(reg) = self.streams.lock() else {
            return;
        };
        if let Some(active) = reg.active.get(&conversation_id)
            && let Some(msg) = tree.get_mut(active.message_id)
        {
            msg.content.clone_from(&active.content);
            msg.reasoning.clone_from(&active.reasoning);
            msg.tool_calls.clone_from(&active.tool_calls);
            msg.status = MessageStatus::Streaming;
        } else if let Some(term) = reg.last_terminal.get(&conversation_id)
            && let Some(msg) = tree.get_mut(term.message.id)
            && msg.status.is_in_progress()
        {
            msg.content.clone_from(&term.message.content);
            msg.reasoning.clone_from(&term.message.reasoning);
            msg.tool_calls.clone_from(&term.message.tool_calls);
            msg.usage = term.message.usage;
            msg.latency = term.message.latency;
            msg.status = term.message.status.clone();
        }
    }

    fn overlay_and_emit_selected_conversation(
        &self,
        mut tree: ConversationTree,
        conversation_id: ConversationId,
        selection_seq: u64,
        pre_load_terminal_seq: u64,
    ) {
        let Ok(reg) = self.streams.lock() else {
            return;
        };
        if self.current_selection_seq() != selection_seq
            || reg.deleted_conversations.contains(&conversation_id)
        {
            return;
        }
        if let Some(active) = reg.active.get(&conversation_id)
            && let Some(msg) = tree.get_mut(active.message_id)
        {
            msg.content.clone_from(&active.content);
            msg.reasoning.clone_from(&active.reasoning);
            msg.tool_calls.clone_from(&active.tool_calls);
            msg.status = MessageStatus::Streaming;
        } else if let Some(term) = reg.last_terminal.get(&conversation_id)
            && (term.seq > pre_load_terminal_seq
                || tree
                    .get(term.message.id)
                    .is_some_and(|m| m.status.is_in_progress()))
            && let Some(msg) = tree.get_mut(term.message.id)
        {
            msg.content.clone_from(&term.message.content);
            msg.reasoning.clone_from(&term.message.reasoning);
            msg.tool_calls.clone_from(&term.message.tool_calls);
            msg.usage = term.message.usage;
            msg.latency = term.message.latency;
            msg.status = term.message.status.clone();
        }

        // Emit while holding the stream registry lock so no StreamDelta or StreamFinished
        // can interleave out-of-order with the overlaid snapshot.
        self.emit(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });
    }

    fn finalize_stream_and_emit(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        suppress_events: &AtomicBool,
        terminal_snapshot: &Message,
        event: CoreEvent,
    ) -> bool {
        let Ok(mut reg) = self.streams.lock() else {
            return false;
        };
        let is_suppressed = suppress_events.load(Ordering::SeqCst)
            || reg.deleted_conversations.contains(&conversation_id);
        if is_suppressed {
            if matches!(reg.active.get(&conversation_id), Some(active) if active.message_id == message_id)
            {
                reg.active.remove(&conversation_id);
            }
            return false;
        }
        // Update the cached message before removing `reg.active` and emitting the terminal
        // event so immediate follow-up commands (Send/Edit/Regenerate/Switch) cannot see
        // `reg.active` empty while reading a stale `Streaming` snapshot from `tree_cache`.
        // Lock order is strictly `streams` -> `tree_cache`.
        self.update_cached_message(conversation_id, terminal_snapshot);
        if matches!(reg.active.get(&conversation_id), Some(active) if active.message_id == message_id)
        {
            reg.active.remove(&conversation_id);
        }
        reg.record_terminal(conversation_id, terminal_snapshot.clone());
        self.emit(event);
        true
    }

    fn tree_cache_epoch(&self) -> u64 {
        self.tree_cache.lock().map_or(0, |cache| cache.epoch())
    }

    fn cached_tree_clone(&self, conversation_id: ConversationId) -> Option<ConversationTree> {
        self.tree_cache
            .lock()
            .ok()
            .and_then(|mut cache| cache.get_cloned(conversation_id))
    }

    fn take_cached_tree(&self, conversation_id: ConversationId) -> (Option<ConversationTree>, u64) {
        self.tree_cache
            .lock()
            .map_or((None, 0), |mut cache| cache.take(conversation_id))
    }

    fn cache_tree(&self, tree: ConversationTree) {
        let cid = tree.conversation().id;
        if self.is_conversation_deleted(cid) {
            return;
        }
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.insert(tree);
        }
    }

    fn cache_tree_if_fresh(&self, tree: ConversationTree, expected_epoch: u64) {
        let cid = tree.conversation().id;
        if self.is_conversation_deleted(cid) {
            return;
        }
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.insert_if_fresh(tree, expected_epoch);
        }
    }

    fn invalidate_cached_tree(&self, conversation_id: ConversationId) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.remove(conversation_id);
        }
    }

    fn clear_tree_cache(&self) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.clear();
        }
    }

    fn update_cached_conversation(&self, conversation: &Conversation) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.update_conversation(conversation);
        }
    }

    fn update_cached_message(&self, conversation_id: ConversationId, message: &Message) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.update_message(conversation_id, message);
        }
    }

    fn append_cached_message_content(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        content_delta: &str,
        reasoning_delta: Option<&str>,
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.append_message_content(
                conversation_id,
                message_id,
                content_delta,
                reasoning_delta,
            );
        }
    }

    fn update_cached_message_tool_calls(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_calls: &[ToolCallRecord],
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.update_message_tool_calls(conversation_id, message_id, tool_calls);
        }
    }

    fn clear_cached_folder(&self, folder_id: FolderId) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.clear_folder(folder_id);
        }
    }

    fn clear_cached_preset(&self, preset_id: PresetId) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.clear_preset(preset_id);
        }
    }

    fn cached_pricing(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<shale_core::ModelPricing> {
        if let Some(pid) = provider_id
            && let Some(pricing) = self.model_catalog_by_provider.lock().ok().and_then(|map| {
                map.get(&pid)?
                    .iter()
                    .find(|m| m.id == model_id)
                    .and_then(|m| m.pricing)
            })
        {
            return Some(pricing);
        }
        self.model_catalog.lock().ok().and_then(|map| {
            map.get(&provider)?
                .iter()
                .find(|m| m.id == model_id)
                .and_then(|m| m.pricing)
        })
    }

    fn cached_max_output_tokens(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<u32> {
        let find_limit = |models: &[ModelInfo]| -> Option<u32> {
            models
                .iter()
                .find(|m| m.id == model_id)
                .map(|m| m.max_output_tokens)
                .filter(|&n| n > 0)
                .or_else(|| {
                    let bare = model_id.rsplit_once('/').map_or(model_id, |(_, tail)| tail);
                    models
                        .iter()
                        .find(|m| m.id == bare)
                        .map(|m| m.max_output_tokens)
                        .filter(|&n| n > 0)
                })
        };
        if let Some(pid) = provider_id
            && let Some(limit) = self
                .model_catalog_by_provider
                .lock()
                .ok()
                .and_then(|map| find_limit(map.get(&pid)?))
        {
            return Some(limit);
        }
        self.model_catalog
            .lock()
            .ok()
            .and_then(|map| find_limit(map.get(&provider)?))
    }

    fn cached_context_window(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<u32> {
        let find_window = |models: &[ModelInfo]| -> Option<u32> {
            models
                .iter()
                .find(|m| m.id == model_id)
                .map(|m| m.context_window)
                .filter(|&n| n > 0)
                .or_else(|| {
                    let bare = model_id.rsplit_once('/').map_or(model_id, |(_, tail)| tail);
                    models
                        .iter()
                        .find(|m| m.id == bare)
                        .map(|m| m.context_window)
                        .filter(|&n| n > 0)
                })
        };
        if let Some(pid) = provider_id
            && let Some(window) = self
                .model_catalog_by_provider
                .lock()
                .ok()
                .and_then(|map| find_window(map.get(&pid)?))
        {
            return Some(window);
        }
        self.model_catalog
            .lock()
            .ok()
            .and_then(|map| find_window(map.get(&provider)?))
    }

    async fn emit_conversations_loaded(self: &Arc<Self>) -> Option<ConversationId> {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || {
            let conversations = store.list_conversations()?;
            let folders = store.list_folders()?;
            Ok::<_, shale_store::StoreError>((conversations, folders))
        })
        .await
        {
            Ok(Ok((conversations, folders))) => {
                let first_id = conversations.first().map(|c| c.id);
                self.emit(CoreEvent::ConversationsLoaded {
                    conversations,
                    folders,
                });
                first_id
            }
            Ok(Err(err)) => {
                self.notify(
                    NotificationLevel::Error,
                    "Storage Error",
                    format!("Failed to load conversations: {err}"),
                );
                None
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while loading conversations");
                None
            }
        }
    }

    /// Queries a single conversation's denormalized sidebar summary by primary
    /// key and emits [`CoreEvent::ConversationSummaryUpdated`], avoiding a full
    /// sidebar table scan and full list resend.
    async fn emit_conversation_summary_updated(self: &Arc<Self>, conversation_id: ConversationId) {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || store.get_conversation_summary(conversation_id))
            .await
        {
            Ok(Ok(summary)) => {
                if !self.is_conversation_deleted(conversation_id) {
                    self.emit(CoreEvent::ConversationSummaryUpdated { summary });
                }
            }
            Ok(Err(shale_store::StoreError::NotFound { .. }))
                if self.is_conversation_deleted(conversation_id) => {}
            Ok(Err(err)) => {
                tracing::warn!(
                    error = %err,
                    conversation_id = %conversation_id,
                    "failed to load conversation summary"
                );
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    conversation_id = %conversation_id,
                    "blocking task panicked while loading conversation summary"
                );
            }
        }
    }

    async fn emit_providers_updated(self: &Arc<Self>) {
        let gen_before = self
            .provider_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation;
        let store = Arc::clone(&self.store);
        let secrets = Arc::clone(&self.secrets);
        match tokio::task::spawn_blocking(move || {
            let providers = store.list_provider_configs()?;
            let mut configured_keys = Vec::new();
            let mut configured_provider_ids = Vec::new();
            for cfg in &providers {
                let has_keychain = secrets.has(&cfg.keychain_account).unwrap_or(false);
                let has_env = resolve_env_api_key(cfg).is_some();
                if has_keychain || has_env {
                    configured_provider_ids.push(cfg.id);
                    if !configured_keys.contains(&cfg.kind) {
                        configured_keys.push(cfg.kind);
                    }
                }
            }
            Ok::<_, shale_store::StoreError>((providers, configured_keys, configured_provider_ids))
        })
        .await
        {
            Ok(Ok((providers, configured_keys, configured_provider_ids))) => {
                {
                    let mut cache = self
                        .provider_cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if cache.generation == gen_before {
                        if cache.configs.is_none() {
                            cache.configs = Some(providers.clone());
                        }
                        let live_ids: HashSet<ProviderId> =
                            providers.iter().map(|cfg| cfg.id).collect();
                        if let Ok(mut by_id) = self.model_catalog_by_provider.lock() {
                            by_id.retain(|id, _| live_ids.contains(id));
                        }
                    }
                }
                self.emit(CoreEvent::ProvidersUpdated {
                    providers,
                    configured_keys,
                    configured_provider_ids,
                });
            }
            Ok(Err(err)) => {
                self.notify(
                    NotificationLevel::Error,
                    "Provider Configuration Error",
                    format!("Failed to load providers: {err}"),
                );
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while loading providers");
            }
        }
    }

    async fn emit_presets_updated(self: &Arc<Self>) {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || {
            let presets = store.list_presets()?;
            let active = store
                .get_setting(ACTIVE_PRESET_SETTING_KEY)?
                .and_then(|raw| raw.parse::<PresetId>().ok());
            Ok::<_, shale_store::StoreError>((presets, active))
        })
        .await
        {
            Ok(Ok((presets, active_preset_id))) => {
                self.emit(CoreEvent::PresetsUpdated {
                    presets,
                    active_preset_id,
                });
            }
            Ok(Err(err)) => {
                self.notify(
                    NotificationLevel::Error,
                    "Preset Error",
                    format!("Failed to load presets: {err}"),
                );
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while loading presets");
            }
        }
    }

    async fn emit_prompt_templates_updated(self: &Arc<Self>) {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || store.list_prompt_templates()).await {
            Ok(Ok(templates)) => {
                self.emit(CoreEvent::PromptTemplatesUpdated { templates });
            }
            Ok(Err(err)) => {
                self.notify(
                    NotificationLevel::Error,
                    "Prompt Library Error",
                    format!("Failed to load prompt templates: {err}"),
                );
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "blocking task panicked while loading prompt templates"
                );
            }
        }
    }

    async fn emit_knowledge_folders_updated(self: &Arc<Self>) {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || {
            let folders = store.list_knowledge_folders()?;
            let files = store.list_indexed_files("", 200).unwrap_or_default();
            Ok::<_, shale_store::StoreError>((folders, files))
        })
        .await
        {
            Ok(Ok((folders, files))) => {
                let summaries = folders
                    .into_iter()
                    .map(knowledge_folder_to_summary)
                    .collect();
                self.emit(CoreEvent::KnowledgeFoldersUpdated { folders: summaries });
                self.emit(CoreEvent::IndexedFilesLoaded { files });
            }
            Ok(Err(err)) => {
                self.notify(
                    NotificationLevel::Error,
                    "Knowledge Base Error",
                    format!("Failed to load knowledge folders: {err}"),
                );
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while loading knowledge folders");
            }
        }
    }

    async fn emit_cost_summary(self: &Arc<Self>) {
        let period = self
            .active_cost_period
            .lock()
            .map(|guard| *guard)
            .unwrap_or_default();
        self.emit_cost_summary_for_period(period).await;
    }

    async fn emit_cost_summary_for_period(self: &Arc<Self>, period: CostPeriod) {
        let cancel = BackgroundTaskCancel::new(&self.shutdown);
        self.emit_cost_summary_for_period_cancellable(period, &cancel)
            .await;
    }

    async fn emit_cost_summary_for_period_cancellable(
        self: &Arc<Self>,
        period: CostPeriod,
        cancel: &BackgroundTaskCancel,
    ) {
        if cancel.is_cancelled() {
            return;
        }
        let store = Arc::clone(&self.store);
        let cancel_flag = cancel.flag();
        let bridge_cancel = cancel.clone();
        let bridge = tokio::spawn(async move {
            bridge_cancel.cancelled().await;
        });
        let now = Utc::now();
        let res = tokio::task::spawn_blocking(move || {
            if cancel_flag.load(Ordering::Acquire) {
                return Ok(None);
            }
            let summary = store.compute_cost_summary_for_period(period, now)?;
            if cancel_flag.load(Ordering::Acquire) {
                return Ok(None);
            }
            let monthly_summary = if period == CostPeriod::Last30Days {
                summary.clone()
            } else {
                store.compute_cost_summary_for_period(CostPeriod::Last30Days, now)?
            };
            Ok::<_, shale_store::StoreError>(Some((summary, monthly_summary)))
        })
        .await;

        bridge.abort();

        if cancel.is_cancelled() {
            return;
        }
        match res {
            Ok(Ok(Some((summary, monthly_summary)))) => {
                if let Ok(mut guard) = self.cost_cache.lock() {
                    let mut summaries = HashMap::new();
                    summaries.insert(CostPeriod::Last30Days, monthly_summary.clone());
                    summaries.insert(period, summary.clone());
                    *guard = Some(CostSummaryCache {
                        as_of: now,
                        summaries,
                    });
                }
                let superseded = self
                    .background_tasks
                    .lock()
                    .map(|reg| reg.pending_cost_period.is_some())
                    .unwrap_or(false);
                if !superseded {
                    let monthly_spend = monthly_summary.total_cost_usd;
                    self.emit(CoreEvent::CostSummaryUpdated {
                        period,
                        summary,
                        monthly_summary: Some(monthly_summary),
                    });
                    self.evaluate_monthly_spend_guardrail(monthly_spend);
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "failed to compute cost summary");
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while computing cost summary");
            }
        }
    }

    /// Evaluates current monthly spend against configured guardrail thresholds and
    /// emits a single [`CoreEvent::BudgetThresholdCrossed`] (plus notification toast)
    /// per upward threshold crossing (`warning_pct` / `100%`) per calendar month.
    fn evaluate_monthly_spend_guardrail(&self, current_monthly_spend_usd: f64) {
        let prefs = self.current_preferences();
        if prefs.monthly_budget_usd <= 0.0 || !prefs.monthly_budget_usd.is_finite() {
            return;
        }
        let warning_ratio = (prefs.budget_warning_pct / 100.0).clamp(0.01, 1.0);
        let guardrail = SpendGuardrail::from_budget_ratio(prefs.monthly_budget_usd, warning_ratio);
        let eval = guardrail.evaluate(SpendScope::Monthly, current_monthly_spend_usd, 0.0);

        let now = Utc::now();
        let current_month = (now.year(), now.month());
        let crossed = self.budget_alert_state.lock().ok().and_then(|mut alert| {
            if alert.month_key != current_month {
                alert.month_key = current_month;
                alert.last_notified_status = SpendStatus::Ok;
            }
            if eval.status > alert.last_notified_status {
                alert.last_notified_status = eval.status;
                Some(eval.status)
            } else {
                None
            }
        });

        match crossed {
            Some(SpendStatus::SoftLimitReached) => {
                let threshold_pct = prefs.budget_warning_pct.round().clamp(1.0, 99.0) as u8;
                self.emit(CoreEvent::BudgetThresholdCrossed {
                    scope: SpendScope::Monthly,
                    threshold_pct,
                    current_spend_usd: current_monthly_spend_usd,
                    budget_usd: prefs.monthly_budget_usd,
                });
                self.notify(
                    NotificationLevel::Warning,
                    format!("Monthly Spend Reached {threshold_pct}%"),
                    format!(
                        "${current_monthly_spend_usd:.2} of ${:.2} monthly budget used.",
                        prefs.monthly_budget_usd
                    ),
                );
            }
            Some(SpendStatus::HardLimitReached) => {
                self.emit(CoreEvent::BudgetThresholdCrossed {
                    scope: SpendScope::Monthly,
                    threshold_pct: 100,
                    current_spend_usd: current_monthly_spend_usd,
                    budget_usd: prefs.monthly_budget_usd,
                });
                self.notify(
                    NotificationLevel::Error,
                    "Monthly Spend Cap Reached",
                    format!(
                        "${current_monthly_spend_usd:.2} reached your ${:.2} monthly budget.",
                        prefs.monthly_budget_usd
                    ),
                );
            }
            Some(SpendStatus::Ok) | None => {}
        }
    }

    fn current_preferences(&self) -> AppPreferences {
        self.preferences
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    fn set_cached_preferences(&self, prefs: &AppPreferences) {
        if let Ok(mut guard) = self.preferences.lock() {
            *guard = prefs.clone();
        }
        // Reset monthly alert floor if the user raised their budget above current spend,
        // so future crossings against the new budget fire cleanly.
        let cached_monthly_spend = self.cost_cache.lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .and_then(|cache| cache.summaries.get(&CostPeriod::Last30Days))
                .map(|s| s.total_cost_usd)
        });
        if let Some(spend) = cached_monthly_spend {
            let warning_ratio = (prefs.budget_warning_pct / 100.0).clamp(0.01, 1.0);
            let guardrail =
                SpendGuardrail::from_budget_ratio(prefs.monthly_budget_usd, warning_ratio);
            let current_status = guardrail.evaluate(SpendScope::Monthly, spend, 0.0).status;
            if let Ok(mut alert) = self.budget_alert_state.lock()
                && current_status < alert.last_notified_status
            {
                alert.last_notified_status = current_status;
            }
        }
    }

    fn reevaluate_monthly_spend_guardrail_from_cache(&self) {
        let cached_monthly_spend = self.cost_cache.lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .and_then(|cache| cache.summaries.get(&CostPeriod::Last30Days))
                .map(|s| s.total_cost_usd)
        });
        if let Some(spend) = cached_monthly_spend {
            self.evaluate_monthly_spend_guardrail(spend);
        }
    }

    fn mark_manually_renamed(&self, conversation_id: ConversationId) {
        if let Ok(mut set) = self.manually_renamed_conversations.lock() {
            set.insert(conversation_id);
        }
    }

    fn clear_manually_renamed(&self, conversation_id: ConversationId) {
        if let Ok(mut set) = self.manually_renamed_conversations.lock() {
            set.remove(&conversation_id);
        }
    }

    fn is_manually_renamed(&self, conversation_id: ConversationId) -> bool {
        self.manually_renamed_conversations
            .lock()
            .map(|set| set.contains(&conversation_id))
            .unwrap_or(false)
    }

    /// Incrementally applies a single newly finished request's usage to the
    /// in-memory [`CostSummaryCache`] and emits [`CoreEvent::CostSummaryUpdated`]
    /// without acquiring the SQLite store lock.
    async fn record_incremental_cost(
        self: &Arc<Self>,
        provider_kind: ProviderKind,
        model_id: &str,
        usage: TokenUsage,
        explicit_cost_usd: Option<f64>,
    ) {
        if model_id.is_empty() {
            return;
        }
        let active_period = self
            .active_cost_period
            .lock()
            .map(|guard| *guard)
            .unwrap_or_default();
        let resolved_cost = explicit_cost_usd
            .filter(|usd| usd.is_finite() && *usd >= 0.0)
            .or_else(|| estimate_cost_for_model(provider_kind, model_id, &usage));

        let cached_event = self.cost_cache.lock().ok().and_then(|mut guard| {
            let cache = guard.as_mut()?;
            if !cache.summaries.contains_key(&active_period)
                || !cache.summaries.contains_key(&CostPeriod::Last30Days)
            {
                return None;
            }
            for summary in cache.summaries.values_mut() {
                summary.add_entry(provider_kind, model_id, usage, resolved_cost);
            }
            let summary = cache.summaries.get(&active_period)?.clone();
            let monthly_summary = cache.summaries.get(&CostPeriod::Last30Days)?.clone();
            Some((summary, monthly_summary))
        });

        if let Some((summary, monthly_summary)) = cached_event {
            let monthly_spend = monthly_summary.total_cost_usd;
            self.emit(CoreEvent::CostSummaryUpdated {
                period: active_period,
                summary,
                monthly_summary: Some(monthly_summary),
            });
            self.evaluate_monthly_spend_guardrail(monthly_spend);
        } else {
            self.emit_cost_summary_for_period(active_period).await;
        }
    }

    /// Incrementally records a completed/cancelled/errored assistant message's
    /// usage if present, doing zero work when `usage` is `None`.
    async fn record_message_cost(self: &Arc<Self>, message: &Message) {
        if let (Some(usage), Some(provider_kind), Some(model_id)) = (
            message.usage,
            message.provider_id,
            message.model_id.as_deref(),
        ) {
            self.record_incremental_cost(provider_kind, model_id, usage, None)
                .await;
        }
    }

    /// Incrementally subtracts usage entries belonging to a deleted
    /// conversation from the in-memory [`CostSummaryCache`] without rescanning
    /// the `messages` table. No-ops when the deleted conversation had no usage.
    async fn remove_incremental_cost(
        self: &Arc<Self>,
        removed: &[(DateTime<Utc>, ProviderKind, String, TokenUsage)],
    ) {
        if removed.is_empty() {
            return;
        }
        let active_period = self
            .active_cost_period
            .lock()
            .map(|guard| *guard)
            .unwrap_or_default();

        let cached_event = self.cost_cache.lock().ok().and_then(|mut guard| {
            let cache = guard.as_mut()?;
            if !cache.summaries.contains_key(&active_period)
                || !cache.summaries.contains_key(&CostPeriod::Last30Days)
            {
                return None;
            }
            let as_of = cache.as_of;
            for (&period, summary) in &mut cache.summaries {
                let cutoff = period.since(as_of);
                for (created_at, kind, model, usage) in removed {
                    if cutoff.is_none_or(|c| *created_at >= c) {
                        let cost = estimate_cost_for_model(*kind, model, usage);
                        summary.remove_entry(*kind, model, *usage, cost);
                    }
                }
            }
            let summary = cache.summaries.get(&active_period)?.clone();
            let monthly_summary = cache.summaries.get(&CostPeriod::Last30Days)?.clone();
            Some((summary, monthly_summary))
        });

        if let Some((summary, monthly_summary)) = cached_event {
            self.emit(CoreEvent::CostSummaryUpdated {
                period: active_period,
                summary,
                monthly_summary: Some(monthly_summary),
            });
        } else {
            self.emit_cost_summary_for_period(active_period).await;
        }
    }

    fn emit_mcp_snapshot(&self) {
        self.emit(CoreEvent::McpServersUpdated {
            servers: self.mcp.servers(),
            tools: self.mcp.tools(),
        });
    }

    /// Re-applies persisted server-scoped `Always allow` keys onto connected MCP
    /// servers, binding each grant to the live tool's `input_schema`.
    fn sync_saved_always_allow_to_mcp(&self) {
        let desired: Vec<String> = self
            .saved_always_allow
            .lock()
            .map(|list| list.clone())
            .unwrap_or_default();
        for key in &desired {
            if let Some((server_id, tool_name)) = parse_scoped_tool_key(key) {
                let _ = self.mcp.set_always_allow(server_id, tool_name, true);
            }
        }
    }

    /// Invalidates cached provider configurations and built LLM clients.
    ///
    /// Called on any provider configuration or API key mutation so subsequent
    /// turns, Arena columns, Quick Ask requests, and model refreshes observe the
    /// updated settings and credentials immediately.
    fn invalidate_provider_cache(&self) {
        let waiters: Vec<Arc<watch::Sender<bool>>> = {
            let mut cache = self
                .provider_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.generation = cache.generation.wrapping_add(1);
            cache.configs = None;
            cache.entries.clear();
            if cache.entries.capacity() > MAX_IDLE_PROVIDER_CACHE_CAPACITY {
                cache.entries.shrink_to(MAX_IDLE_PROVIDER_CACHE_CAPACITY);
            }
            let waiters = cache.in_flight.drain().map(|(_, tx)| tx).collect();
            if cache.in_flight.capacity() > MAX_IDLE_PROVIDER_CACHE_CAPACITY {
                cache.in_flight.shrink_to(MAX_IDLE_PROVIDER_CACHE_CAPACITY);
            }
            waiters
        };
        for tx in waiters {
            let _ = tx.send(true);
        }
    }

    /// Loads or reuses the matching [`ProviderConfig`] (by explicit `provider_id`
    /// when given, falling back to `provider_kind`) and its [`LlmProvider`] client.
    async fn resolve_provider_client(
        self: &Arc<Self>,
        provider_id: Option<ProviderId>,
        provider_kind: ProviderKind,
    ) -> Result<(ProviderConfig, Arc<dyn shale_providers::LlmProvider>), String> {
        enum LookupStep {
            Hit(ProviderConfig, Arc<dyn shale_providers::LlmProvider>),
            LoadConfigs(u64),
            WaitInFlight(watch::Receiver<bool>),
            Build {
                generation: u64,
                cache_key: ProviderCacheKey,
                cfg: ProviderConfig,
                guard: InFlightGuard,
            },
        }

        let (generation, cache_key, cfg, _guard) = loop {
            let step = {
                let mut cache = self
                    .provider_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let generation = cache.generation;
                if let Some(configs) = cache.configs.as_ref() {
                    let (cache_key, cfg) =
                        select_provider_config(configs, provider_id, provider_kind)
                            .map_err(|e| format!("failed to load provider config: {e}"))?;
                    if let Some(entry) = cache.entries.get(&cache_key)
                        && entry.config == cfg
                    {
                        tracing::trace!(
                            provider_id = %cfg.id,
                            key_fp = ?entry.key_fingerprint.map(|fp| [fp[0], fp[1], fp[2], fp[3]]),
                            "reusing cached provider client"
                        );
                        LookupStep::Hit(entry.config.clone(), Arc::clone(&entry.client))
                    } else if let Some(tx) = cache.in_flight.get(&cache_key) {
                        LookupStep::WaitInFlight(tx.subscribe())
                    } else {
                        let (tx, _rx) = watch::channel(false);
                        let tx = Arc::new(tx);
                        cache.in_flight.insert(cache_key, Arc::clone(&tx));
                        LookupStep::Build {
                            generation,
                            cache_key,
                            cfg,
                            guard: InFlightGuard {
                                state: Arc::clone(self),
                                key: cache_key,
                                tx,
                            },
                        }
                    }
                } else {
                    LookupStep::LoadConfigs(generation)
                }
            };

            match step {
                LookupStep::Hit(cfg, client) => return Ok((cfg, client)),
                LookupStep::WaitInFlight(mut rx) => {
                    let _ = rx.wait_for(|done| *done).await;
                }
                LookupStep::LoadConfigs(generation) => {
                    let store = Arc::clone(&self.store);
                    let configs =
                        tokio::task::spawn_blocking(move || store.list_provider_configs())
                            .await
                            .map_err(|e| format!("failed to load provider config: {e}"))?
                            .map_err(|e| format!("failed to load provider config: {e}"))?;
                    let mut cache = self
                        .provider_cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if cache.generation == generation && cache.configs.is_none() {
                        cache.configs = Some(configs);
                    }
                }
                LookupStep::Build {
                    generation,
                    cache_key,
                    cfg,
                    guard,
                } => break (generation, cache_key, cfg, guard),
            }
        };

        let secrets = Arc::clone(&self.secrets);
        let http_pool = Arc::clone(&self.http_client_pool);
        let cfg_for_build = cfg.clone();
        let (key_fingerprint, client) = tokio::task::spawn_blocking(move || {
            let mut key = secrets
                .get(&cfg_for_build.keychain_account)
                .ok()
                .flatten()
                .filter(|k| !k.is_empty());

            if key.is_none() {
                key = resolve_env_api_key(&cfg_for_build);
            }
            let key_fingerprint = key.as_ref().map(|k| sha256(k.expose().as_bytes()));
            let client = build_provider_with_pool(&cfg_for_build, key, &http_pool)
                .map_err(|e| e.to_string())?;
            Ok::<_, String>((key_fingerprint, client))
        })
        .await
        .map_err(|e| format!("failed to load provider config: {e}"))??;

        {
            let mut cache = self
                .provider_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.generation == generation {
                cache.entries.insert(
                    cache_key,
                    CachedProviderEntry {
                        config: cfg.clone(),
                        key_fingerprint,
                        client: Arc::clone(&client),
                    },
                );
            }
        }
        Ok((cfg, client))
    }
}

fn select_provider_config(
    configs: &[ProviderConfig],
    provider_id: Option<ProviderId>,
    provider_kind: ProviderKind,
) -> Result<(ProviderCacheKey, ProviderConfig), shale_store::StoreError> {
    if let Some(pid) = provider_id {
        let cfg = configs
            .iter()
            .find(|c| c.id == pid)
            .cloned()
            .ok_or_else(|| shale_store::StoreError::NotFound {
                entity: "provider",
                id: pid.to_string(),
            })?;
        Ok((ProviderCacheKey::ById(cfg.id), cfg))
    } else {
        let matching: Vec<&ProviderConfig> =
            configs.iter().filter(|c| c.kind == provider_kind).collect();
        let chosen = matching
            .iter()
            .rev()
            .find(|c| c.enabled && !c.base_url.trim().is_empty())
            .or_else(|| {
                matching
                    .iter()
                    .rev()
                    .find(|c| !c.base_url.trim().is_empty())
            })
            .or_else(|| matching.last())
            .copied()
            .cloned();
        match chosen {
            Some(cfg) => Ok((ProviderCacheKey::ById(cfg.id), cfg)),
            None => {
                let fallback = ProviderConfig::default_configs()
                    .into_iter()
                    .find(|c| c.kind == provider_kind)
                    .unwrap_or_else(|| ProviderConfig::for_kind(provider_kind));
                Ok((ProviderCacheKey::DefaultKind(provider_kind), fallback))
            }
        }
    }
}

fn resolve_preset_for_config(cfg: &ProviderConfig) -> Option<shale_providers::ProviderPreset> {
    if let Some(slug) = cfg.keychain_account.strip_prefix("provider:")
        && let Some(preset) = find_provider_preset(slug)
    {
        return Some(preset);
    }
    find_provider_preset_by_url(&cfg.base_url).or_else(|| find_provider_preset(&cfg.display_name))
}

fn resolve_env_api_key(cfg: &ProviderConfig) -> Option<SecretKey> {
    if let Some(env_var) = cfg.kind.env_var_name()
        && let Some(key) = read_api_key_from_env(env_var)
    {
        return Some(key);
    }
    if let Some(preset) = resolve_preset_for_config(cfg)
        && let Some(key) = preset.read_env_api_key()
    {
        return Some(key);
    }
    None
}

fn knowledge_folder_to_summary(f: shale_store::KnowledgeFolder) -> KnowledgeFolderSummary {
    KnowledgeFolderSummary {
        id: f.id,
        name: f.name,
        root_path: f.root_path,
        enabled: f.enabled,
        doc_count: f.doc_count,
        chunk_count: f.chunk_count,
        last_indexed_at: f.last_indexed_at,
    }
}

fn cited_passage_to_citation(p: shale_store::CitedPassage) -> KnowledgeCitation {
    KnowledgeCitation {
        citation_index: p.citation_index,
        folder_id: p.folder_id,
        relative_path: p.relative_path,
        start_line: p.start_line,
        end_line: p.end_line,
        excerpt: p.excerpt,
        score: p.score,
    }
}

async fn run_search_worker(state: Arc<EngineState>) {
    loop {
        tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => break,
            _ = state.search.notify.notified() => {}
        }

        loop {
            if state.shutdown.is_cancelled() {
                return;
            }
            let next_req = state
                .search
                .pending
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            let Some(req) = next_req else {
                break;
            };
            if req.seq != state.search.latest_seq.load(Ordering::SeqCst) {
                continue;
            }

            let store = Arc::clone(&state.store);
            let q = req.query.clone();
            let limit = req.limit;
            let res = tokio::task::spawn_blocking(move || store.search_messages(&q, limit)).await;

            if state.shutdown.is_cancelled() {
                return;
            }
            if req.seq != state.search.latest_seq.load(Ordering::SeqCst) {
                continue;
            }

            match res {
                Ok(Ok((hits, elapsed_ms))) => {
                    state.emit_search_result_if_latest(req.seq, req.query, hits, elapsed_ms);
                }
                Ok(Err(err)) => {
                    state.notify_search_error_if_latest(
                        req.seq,
                        format!("FTS5 query failed: {err}"),
                    );
                }
                Err(err) => {
                    tracing::error!(error = %err, "search task panicked");
                }
            }
        }
    }
}

async fn run_engine_loop(
    state: Arc<EngineState>,
    mut cmd_rx: mpsc::UnboundedReceiver<AppCommand>,
    startup_max_seq: Option<i64>,
) {
    if state.shutdown.is_cancelled() {
        shutdown_engine(&state).await;
        return;
    }

    let bootstrap_tasks = spawn_bootstrap(&state, startup_max_seq);

    loop {
        tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => break,
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                dispatch_command(&state, cmd);
            }
        }
    }

    state.shutdown.cancel();
    for task in bootstrap_tasks {
        task.abort();
    }
    shutdown_engine(&state).await;
}

async fn shutdown_engine(state: &Arc<EngineState>) {
    // Cancel all in-flight streams, arenas, tracked background tasks, and MCP child processes cleanly.
    if let Ok(mut reg) = state.streams.lock() {
        for (_, active) in reg.active.drain() {
            active.cancel.cancel();
            let _ = active.done_tx.send(true);
        }
        reg.last_terminal.clear();
    }
    if let Ok(mut arenas) = state.active_arenas.lock() {
        for (_, run) in arenas.drain() {
            run.cancel.cancel();
        }
        state.sync_active_arena_count(0);
    }
    state.cancel_and_drain_background_tasks().await;
    state.mcp.cancel_all_pending("application shutting down");
    if let Ok(mut daemon) = state.hotkey_daemon.lock() {
        let _ = daemon.shutdown();
    }
    state.mcp.shutdown().await;
}

async fn wait_for_bootstrap_signal(
    ready_rx: &mut watch::Receiver<bool>,
    shutdown: &CancellationToken,
) -> bool {
    if *ready_rx.borrow() {
        return !shutdown.is_cancelled();
    }
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return false,
            res = ready_rx.changed() => {
                if res.is_err() || *ready_rx.borrow() {
                    return !shutdown.is_cancelled();
                }
            }
        }
    }
}

/// Launches all startup bootstrap work off the command loop so `run_engine_loop`
/// can begin consuming UI commands immediately.
///
/// Keychain-dependent provider checks, MCP server loading/connections, initial
/// conversation tree loading, and cost analytics run in tracked background tasks
/// or keyed FIFO lanes, emitting `CoreEvent::ConversationsLoaded` first and
/// streaming subsequent state updates as each step finishes.
fn spawn_bootstrap(
    state: &Arc<EngineState>,
    startup_max_seq: Option<i64>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut tasks = Vec::new();
    let (convs_ready_tx, convs_ready_rx) = watch::channel(false);
    let (initial_models_ready_tx, initial_models_ready_rx) = watch::channel(false);
    let initial_selection_seq = state.current_selection_seq();

    // 1. Recover interrupted rows from any prior crash (bounded to `startup_max_seq` so
    // early live turns inserted after startup are never clobbered), emit ConversationsLoaded
    // first, publish the built-in model catalog, and (outside quick-ask mode) load the first
    // persisted conversation tree if the user has not already selected another thread.
    {
        let conv_state = Arc::clone(state);
        tasks.push(tokio::spawn(async move {
            if let Some(max_seq) = startup_max_seq
                && max_seq > 0
            {
                let store = Arc::clone(&conv_state.store);
                match tokio::task::spawn_blocking(move || {
                    store.recover_interrupted_messages_up_to(max_seq)
                })
                .await
                {
                    Ok(Ok(repaired)) if repaired > 0 => {
                        tracing::info!(repaired, "marked interrupted messages as cancelled");
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(
                            error = %err,
                            "failed to recover interrupted messages during bootstrap"
                        );
                    }
                    Err(err) => {
                        tracing::error!(
                            error = %err,
                            "blocking task panicked while recovering interrupted messages"
                        );
                    }
                }
            }

            if conv_state.shutdown.is_cancelled() {
                let _ = convs_ready_tx.send(true);
                let _ = initial_models_ready_tx.send(true);
                return;
            }

            let first_conv_id = conv_state.emit_conversations_loaded().await;
            let _ = convs_ready_tx.send(true);
            if conv_state.shutdown.is_cancelled() {
                let _ = initial_models_ready_tx.send(true);
                return;
            }

            let initial_models: Vec<(ProviderKind, Vec<ModelInfo>)> = conv_state
                .model_catalog
                .lock()
                .map(|m| m.iter().map(|(&k, v)| (k, v.clone())).collect())
                .unwrap_or_default();
            for (provider, models) in initial_models {
                conv_state.emit(CoreEvent::ModelsUpdated {
                    provider_id: None,
                    provider,
                    models,
                });
            }
            let _ = initial_models_ready_tx.send(true);

            if conv_state.config.quick_ask_mode {
                return;
            }

            if let Some(first_conv_id) = first_conv_id
                && conv_state.current_selection_seq() == initial_selection_seq
            {
                let tree_state = Arc::clone(&conv_state);
                conv_state.enqueue_conversation_task(first_conv_id, async move {
                    if tree_state.shutdown.is_cancelled()
                        || tree_state.current_selection_seq() != initial_selection_seq
                    {
                        return;
                    }
                    handle_select_conversation(&tree_state, first_conv_id, initial_selection_seq)
                        .await;
                });
            }
        }));
    }

    // 2. Load and emit persisted user preferences (`ui.preferences.v1`) on the Preferences lane.
    {
        let pref_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Preferences, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &pref_state.shutdown).await {
                return;
            }
            let store = Arc::clone(&pref_state.store);
            match tokio::task::spawn_blocking(move || {
                store.get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
            })
            .await
            {
                Ok(Ok(opt_prefs)) => {
                    let mut prefs = opt_prefs.unwrap_or_default();
                    prefs.sanitize();
                    if let Ok(mut saved) = pref_state.saved_always_allow.lock() {
                        saved.clone_from(&prefs.always_allow_tools);
                    }
                    pref_state.set_cached_preferences(&prefs);
                    pref_state.sync_saved_always_allow_to_mcp();
                    pref_state.emit(CoreEvent::PreferencesLoaded { preferences: prefs });
                }
                Ok(Err(err)) => {
                    tracing::warn!(
                        error = %err,
                        "failed to load AppPreferences during bootstrap; using defaults"
                    );
                    pref_state.emit(CoreEvent::PreferencesLoaded {
                        preferences: AppPreferences::default(),
                    });
                }
                Err(err) => {
                    tracing::error!(
                        error = %err,
                        "blocking task panicked while loading AppPreferences"
                    );
                }
            }
        });
    }

    // 3. Emit presets, providers (keychain-backed), knowledge folders, and imported themes
    // on their respective FIFO lanes so slow keychain probes never stall the command loop.
    {
        let preset_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Presets, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &preset_state.shutdown).await {
                return;
            }
            preset_state.emit_presets_updated().await;
            preset_state.emit_prompt_templates_updated().await;
        });
    }

    {
        let provider_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Providers, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &provider_state.shutdown).await {
                return;
            }
            provider_state.emit_providers_updated().await;
        });
    }

    {
        let knowledge_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Knowledge, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &knowledge_state.shutdown).await {
                return;
            }
            knowledge_state.emit_knowledge_folders_updated().await;
        });
    }

    {
        let theme_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Themes, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &theme_state.shutdown).await {
                return;
            }
            let store = Arc::clone(&theme_state.store);
            match tokio::task::spawn_blocking(move || {
                store.get_setting_json::<Vec<shale_core::ShaleThemeTokens>>(
                    IMPORTED_THEMES_SETTING_KEY,
                )
            })
            .await
            {
                Ok(Ok(Some(themes))) if !themes.is_empty() => {
                    theme_state.emit(CoreEvent::ThemesImported { themes });
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    tracing::warn!(
                        error = %err,
                        "failed to load persisted Zed themes during bootstrap"
                    );
                }
                Err(err) => {
                    tracing::error!(
                        error = %err,
                        "blocking task panicked while loading persisted Zed themes"
                    );
                }
            }
        });
    }

    // 4. Spawn live MCP status/tool watcher, then (outside quick-ask mode) load, register,
    // and connect persisted MCP servers on the MCP lane without blocking the command loop.
    {
        const MCP_SNAPSHOT_MIN_INTERVAL: Duration = Duration::from_millis(100);
        let watch_state = Arc::clone(state);
        let mut mcp_rx = watch_state.mcp.subscribe_changes();
        tasks.push(tokio::spawn(async move {
            let mut last_emitted: Option<std::time::Instant> = None;
            loop {
                tokio::select! {
                    _ = watch_state.shutdown.cancelled() => break,
                    res = mcp_rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                        if let Some(prev) = last_emitted {
                            let elapsed = prev.elapsed();
                            if elapsed < MCP_SNAPSHOT_MIN_INTERVAL {
                                let remaining = MCP_SNAPSHOT_MIN_INTERVAL.saturating_sub(elapsed);
                                tokio::select! {
                                    _ = watch_state.shutdown.cancelled() => break,
                                    () = tokio::time::sleep(remaining) => {}
                                }
                                // Mark any additional changes that arrived during the
                                // rate-limit window as seen before emitting one snapshot.
                                let _ = mcp_rx.borrow_and_update();
                            }
                        }
                        watch_state.emit_mcp_snapshot();
                        last_emitted = Some(std::time::Instant::now());
                    }
                }
            }
        }));
    }

    if !state.config.quick_ask_mode {
        let mcp_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx.clone();
        state.enqueue_lane(LaneKey::Mcp, async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &mcp_state.shutdown).await {
                return;
            }
            let store = Arc::clone(&mcp_state.store);
            match tokio::task::spawn_blocking(move || store.list_mcp_servers()).await {
                Ok(Ok(servers)) => {
                    if mcp_state.shutdown.is_cancelled() {
                        return;
                    }
                    for cfg in servers {
                        if mcp_state.shutdown.is_cancelled() {
                            return;
                        }
                        mcp_state.mcp.upsert_server(cfg).await;
                    }
                    if mcp_state.shutdown.is_cancelled() {
                        return;
                    }
                    mcp_state.emit_mcp_snapshot();

                    let connect_state = Arc::clone(&mcp_state);
                    tokio::spawn(async move {
                        tokio::select! {
                            biased;
                            _ = connect_state.shutdown.cancelled() => {}
                            errors = connect_state.mcp.connect_all_enabled() => {
                                if connect_state.shutdown.is_cancelled() {
                                    return;
                                }
                                for (server_id, err) in errors {
                                    tracing::warn!(
                                        server_id = %server_id,
                                        error = %err,
                                        "MCP server failed to connect"
                                    );
                                }
                                connect_state.sync_saved_always_allow_to_mcp();
                                connect_state.emit_mcp_snapshot();
                            }
                        }
                    });
                }
                Ok(Err(err)) => {
                    tracing::warn!(
                        error = %err,
                        "failed to load MCP server configs during bootstrap"
                    );
                }
                Err(err) => {
                    tracing::error!(
                        error = %err,
                        "blocking task panicked while loading MCP servers"
                    );
                }
            }
        });
    }

    // 5. Emit persisted cost analytics in a tracked background task.
    {
        let cost_state = Arc::clone(state);
        let mut ready_rx = convs_ready_rx;
        tasks.push(tokio::spawn(async move {
            if !wait_for_bootstrap_signal(&mut ready_rx, &cost_state.shutdown).await {
                return;
            }
            cost_state.emit_cost_summary().await;
        }));
    }

    // 6. Detached concurrent local server discovery (Ollama :11434, LM Studio :1234).
    // Probes run immediately in parallel, while catalog updates and event emission wait until
    // both `ConversationsLoaded` and built-in `ModelsUpdated` have been emitted so discovery
    // never precedes `ConversationsLoaded` or gets clobbered by the built-in model snapshot.
    // Note: UpdateChecker is strictly manual/opt-in and is NEVER invoked during bootstrap.
    if state.config.auto_detect_local {
        let detect_state = Arc::clone(state);
        let mut models_ready_rx = initial_models_ready_rx;
        tasks.push(tokio::spawn(async move {
            let report = tokio::select! {
                biased;
                _ = detect_state.shutdown.cancelled() => return,
                report = detect_local_servers() => report,
            };
            if !wait_for_bootstrap_signal(&mut models_ready_rx, &detect_state.shutdown).await {
                return;
            }
            let mut online_runtimes = Vec::new();
            for probe in report.online_servers() {
                tracing::info!(
                    provider = %probe.kind,
                    base_url = %probe.base_url,
                    model_count = probe.models.len(),
                    "detected local inference server"
                );
                if let Ok(mut cat) = detect_state.model_catalog.lock() {
                    cat.insert(probe.kind, probe.models.clone());
                }
                detect_state.emit(CoreEvent::ModelsUpdated {
                    provider_id: None,
                    provider: probe.kind,
                    models: probe.models.clone(),
                });
                let (preset_id, display_name) = match probe.kind {
                    ProviderKind::Ollama => ("ollama", "Ollama"),
                    ProviderKind::LmStudio => ("lm-studio", "LM Studio"),
                    other => ("local", other.display_name()),
                };
                online_runtimes.push(DiscoveredRuntimeSummary {
                    preset_id: preset_id.to_owned(),
                    display_name: display_name.to_owned(),
                    kind: probe.kind,
                    base_url: probe.base_url.clone(),
                    online: probe.online,
                    models: probe.models.clone(),
                    detected_server: Some(display_name.to_owned()),
                });
            }
            detect_state.emit(CoreEvent::LocalRuntimesDiscovered {
                runtimes: online_runtimes,
            });
        }));
    }

    tasks
}

/// Dispatches an [`AppCommand`] without ever awaiting I/O inside `run_engine_loop`.
///
/// Urgent control commands (`StopGeneration`, `StopArena`, `ApproveToolCall`, `DenyToolCall`,
/// `SearchConversations`) complete synchronously in microseconds; all SQLite,
/// keychain, filesystem, and MCP lifecycle commands run off-loop in keyed FIFO lanes.
fn dispatch_command(state: &Arc<EngineState>, cmd: AppCommand) {
    match cmd {
        AppCommand::SendMessage {
            conversation_id,
            parent_id,
            content,
            attachments,
            provider_id,
            provider,
            model_id,
            params,
            use_knowledge,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_send_message(
                    &s,
                    conversation_id,
                    parent_id,
                    content,
                    attachments,
                    provider_id,
                    provider,
                    model_id,
                    params,
                    use_knowledge,
                )
                .await;
            });
        }
        AppCommand::EditAndBranch {
            conversation_id,
            target_message_id,
            new_content,
            attachments,
            provider_id,
            provider,
            model_id,
            params,
            use_knowledge,
        } => {
            state.next_selection_seq();
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_edit_and_branch(
                    &s,
                    conversation_id,
                    target_message_id,
                    new_content,
                    attachments,
                    provider_id,
                    provider,
                    model_id,
                    params,
                    use_knowledge,
                )
                .await;
            });
        }
        AppCommand::Regenerate {
            conversation_id,
            assistant_message_id,
            provider_id,
            provider,
            model_id,
            params,
            use_knowledge,
        } => {
            state.next_selection_seq();
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_regenerate(
                    &s,
                    conversation_id,
                    assistant_message_id,
                    provider_id,
                    provider,
                    model_id,
                    params,
                    use_knowledge,
                )
                .await;
            });
        }
        AppCommand::StopGeneration {
            conversation_id,
            message_id,
        } => {
            dispatch_stop_generation(state, conversation_id, message_id);
        }
        AppCommand::StopArena { session_id } => {
            dispatch_stop_arena(state, session_id);
        }
        AppCommand::RunArena { prompt, targets } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Arena, async move {
                handle_run_arena(&s, prompt, targets).await;
            });
        }
        AppCommand::PickArenaWinner {
            session_id,
            column_index,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Arena, async move {
                handle_pick_arena_winner(&s, session_id, column_index).await;
            });
        }
        AppCommand::RunQuickAsk {
            request_id,
            prompt,
            provider_id,
            provider,
            model_id,
            params,
        } => {
            dispatch_run_quick_ask(
                state,
                request_id,
                prompt,
                provider_id,
                provider,
                model_id,
                params,
            );
        }
        AppCommand::CancelQuickAsk { request_id } => {
            dispatch_cancel_quick_ask(state, request_id);
        }
        AppCommand::PromoteQuickAsk {
            prompt,
            response,
            provider,
            model_id,
            usage,
            latency,
        } => {
            // Stop any in-flight ephemeral Quick Ask stream before promoting to a persisted thread.
            // Arena's "Continue →" reuses PromoteQuickAsk; Arena and Quick Ask modes are mutually exclusive.
            dispatch_cancel_quick_ask(state, None);
            state.next_selection_seq();
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_promote_quick_ask(&s, prompt, response, provider, model_id, usage, latency)
                    .await;
            });
        }
        AppCommand::SearchConversations { query, limit } => {
            state.enqueue_search(query, limit);
        }
        AppCommand::SelectConversation { conversation_id } => {
            let selection_seq = state.next_selection_seq();
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_select_conversation(&s, conversation_id, selection_seq).await;
            });
        }
        AppCommand::CreateConversation {
            title,
            folder_id,
            preset_id,
        } => {
            state.next_selection_seq();
            let mut conv = Conversation::new(
                title
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| "New Chat".into()),
            );
            conv.folder_id = folder_id;
            conv.preset_id = preset_id;
            let cid = conv.id;
            let s = Arc::clone(state);
            state.enqueue_conversation_task(cid, async move {
                handle_create_conversation(&s, conv).await;
            });
        }
        AppCommand::RenameConversation {
            conversation_id,
            title,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_rename_conversation(&s, conversation_id, title).await;
            });
        }
        AppCommand::DeleteConversation { conversation_id } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_delete_conversation(&s, conversation_id).await;
            });
        }
        AppCommand::PinConversation {
            conversation_id,
            pinned,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_pin_conversation(&s, conversation_id, pinned).await;
            });
        }
        AppCommand::CreateFolder { name } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Folders, async move {
                handle_create_folder(&s, name).await;
            });
        }
        AppCommand::RenameFolder { folder_id, name } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Folders, async move {
                handle_rename_folder(&s, folder_id, name).await;
            });
        }
        AppCommand::DeleteFolder { folder_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Folders, async move {
                handle_delete_folder(&s, folder_id).await;
            });
        }
        AppCommand::MoveConversationToFolder {
            conversation_id,
            folder_id,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_move_conversation_to_folder(&s, conversation_id, folder_id).await;
            });
        }
        AppCommand::SwitchBranch {
            conversation_id,
            message_id,
            delta,
        } => {
            state.next_selection_seq();
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_switch_branch(&s, conversation_id, message_id, delta).await;
            });
        }
        AppCommand::SelectBranchNode {
            conversation_id,
            message_id,
        } => {
            state.next_selection_seq();
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_select_branch_node(&s, conversation_id, message_id).await;
            });
        }
        AppCommand::ForkConversation {
            conversation_id,
            pivot_message_id,
            new_title,
        } => {
            state.next_selection_seq();
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_fork_conversation(&s, conversation_id, pivot_message_id, new_title).await;
            });
        }
        AppCommand::ApproveToolCall {
            conversation_id,
            message_id,
            tool_call_id,
        } => match state.mcp.approve(tool_call_id) {
            Ok(record) => {
                state.record_tool_call_and_emit(conversation_id, message_id, record, false);
            }
            Err(err) => {
                state.notify(
                    NotificationLevel::Warning,
                    "Tool Approval",
                    format!("Could not approve tool call: {err}"),
                );
            }
        },
        AppCommand::DenyToolCall {
            conversation_id,
            message_id,
            tool_call_id,
            reason,
        } => match state.mcp.deny(tool_call_id, reason) {
            Ok(record) => {
                state.record_tool_call_and_emit(conversation_id, message_id, record, false);
            }
            Err(err) => {
                state.notify(
                    NotificationLevel::Warning,
                    "Tool Denial",
                    format!("Could not deny tool call: {err}"),
                );
            }
        },
        AppCommand::SetToolAlwaysAllow {
            server_id,
            tool_name,
            allowed,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Preferences, async move {
                handle_set_tool_always_allow(&s, server_id, tool_name, allowed).await;
            });
        }
        AppCommand::RefreshModels {
            provider_id,
            provider,
        } => {
            let key = BackgroundTaskKey::RefreshModels {
                provider_id,
                provider,
            };
            let s = Arc::clone(state);
            if !state.try_spawn_background_task(key, move |cancel| async move {
                handle_refresh_models(&s, provider_id, provider, cancel).await;
            }) {
                tracing::debug!(
                    ?provider_id,
                    ?provider,
                    "deduplicated in-flight RefreshModels request"
                );
            }
        }
        AppCommand::SaveProviderConfig { config } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Providers, async move {
                handle_save_provider_config(&s, config).await;
            });
        }
        AppCommand::DeleteProviderConfig { provider_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Providers, async move {
                handle_delete_provider_config(&s, provider_id).await;
            });
        }
        AppCommand::InstallProviderPreset { preset_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Providers, async move {
                handle_install_provider_preset(&s, preset_id).await;
            });
        }
        AppCommand::SaveApiKey {
            provider_id,
            provider,
            account,
            api_key,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Secrets, async move {
                handle_save_api_key(&s, provider_id, provider, account, api_key).await;
            });
        }
        AppCommand::DeleteApiKey {
            provider_id,
            provider,
            account,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Secrets, async move {
                handle_delete_api_key(&s, provider_id, provider, account).await;
            });
        }
        AppCommand::ExportConversation {
            conversation_id,
            format,
            destination_path,
        } => {
            let s = Arc::clone(state);
            if !state.try_spawn_background_task(
                BackgroundTaskKey::ExportConversation(conversation_id),
                move |cancel| async move {
                    handle_export_conversation(
                        &s,
                        conversation_id,
                        format,
                        destination_path,
                        cancel,
                    )
                    .await;
                },
            ) {
                tracing::debug!(
                    %conversation_id,
                    "deduplicated in-flight ExportConversation request"
                );
            }
        }
        AppCommand::ExportArtifact { filename, content } => {
            let s = Arc::clone(state);
            let export_dir_override = state.config.export_dir_override.clone();
            let safe_name = shale_core::sanitize_artifact_filename(
                &filename,
                None,
                shale_core::ArtifactKind::Code,
            );
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&safe_name, &mut hasher);
            let task_key = BackgroundTaskKey::ExportArtifact(std::hash::Hasher::finish(&hasher));
            if !state.try_spawn_background_task(task_key, move |_cancel| async move {
                let res = tokio::task::spawn_blocking(move || {
                    let base = default_export_dir(export_dir_override.as_deref());
                    let target = base.join(&safe_name);
                    write_private_file_atomic(&target, content.as_bytes())?;
                    Ok::<_, shale_store::StoreError>(target)
                })
                .await;
                match res {
                    Ok(Ok(path)) => {
                        s.notify(
                            NotificationLevel::Success,
                            "Artifact Saved",
                            format!("Saved artifact to {}", path.display()),
                        );
                    }
                    Ok(Err(err)) => {
                        s.notify(
                            NotificationLevel::Error,
                            "Artifact Save Failed",
                            format!("Could not save artifact: {err}"),
                        );
                    }
                    Err(err) => {
                        s.notify(
                            NotificationLevel::Error,
                            "Artifact Save Failed",
                            format!("Artifact export task failed: {err}"),
                        );
                    }
                }
            }) {
                tracing::debug!(
                    filename = %filename,
                    "deduplicated in-flight ExportArtifact request"
                );
            }
        }
        AppCommand::ImportChatGpt { source_path } => {
            let s = Arc::clone(state);
            if !state.try_spawn_background_task(
                BackgroundTaskKey::ImportChatGpt,
                move |cancel| async move {
                    handle_import_chatgpt(&s, source_path, cancel).await;
                },
            ) {
                state.notify(
                    NotificationLevel::Info,
                    "ChatGPT Import In Progress",
                    "A ChatGPT import is already running.",
                );
            }
        }
        AppCommand::ImportAuto { source_path } => {
            let s = Arc::clone(state);
            if !state.try_spawn_background_task(
                BackgroundTaskKey::ImportAuto,
                move |cancel| async move {
                    handle_import_auto(&s, source_path, cancel).await;
                },
            ) {
                state.notify(
                    NotificationLevel::Info,
                    "Import In Progress",
                    "An import is already running.",
                );
            }
        }
        AppCommand::ImportExternalConfig { source_path } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_import_external_config(&s, source_path).await;
            });
        }
        AppCommand::DiscoverLocalRuntimes => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_discover_local_runtimes(&s).await;
            });
        }
        AppCommand::AddKnowledgeFolder { path } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Knowledge, async move {
                handle_add_knowledge_folder(&s, path).await;
            });
        }
        AppCommand::RemoveKnowledgeFolder { folder_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Knowledge, async move {
                handle_remove_knowledge_folder(&s, folder_id).await;
            });
        }
        AppCommand::ToggleKnowledgeFolder { folder_id, enabled } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Knowledge, async move {
                handle_toggle_knowledge_folder(&s, folder_id, enabled).await;
            });
        }
        AppCommand::ReindexKnowledgeFolder { folder_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Knowledge, async move {
                handle_reindex_knowledge_folder(&s, folder_id).await;
            });
        }
        AppCommand::AttachFiles { paths } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_attach_files(&s, paths).await;
            });
        }
        AppCommand::FetchUrlContext { url } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_fetch_url_context(&s, url).await;
            });
        }
        AppCommand::SearchKnowledgePreview {
            query,
            folder_ids,
            limit,
        } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_search_knowledge_preview(&s, query, folder_ids, limit).await;
            });
        }
        AppCommand::ListIndexedFiles { query, limit } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_list_indexed_files(&s, query, limit).await;
            });
        }
        AppCommand::CheckForUpdates => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_check_for_updates(&s).await;
            });
        }
        AppCommand::SavePreferences { preferences } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Preferences, async move {
                handle_save_preferences(&s, preferences).await;
            });
        }
        AppCommand::SelectPreset { preset_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_select_preset(&s, preset_id).await;
            });
        }
        AppCommand::SavePreset { preset } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_save_preset(&s, preset).await;
            });
        }
        AppCommand::DeletePreset { preset_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_delete_preset(&s, preset_id).await;
            });
        }
        AppCommand::SavePromptTemplate { template } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_save_prompt_template(&s, template).await;
            });
        }
        AppCommand::DeletePromptTemplate { command } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_delete_prompt_template(&s, command).await;
            });
        }
        AppCommand::RecordPromptTemplateUse { command } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_record_prompt_template_use(&s, command).await;
            });
        }
        AppCommand::ImportPromptTemplates { json, mode } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Presets, async move {
                handle_import_prompt_templates(&s, json, mode).await;
            });
        }
        AppCommand::SaveMcpServer { config } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_save_mcp_server(&s, config).await;
            });
        }
        AppCommand::SetMcpServerEnabled { server_id, enabled } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_set_mcp_server_enabled(&s, server_id, enabled).await;
            });
        }
        AppCommand::DeleteMcpServer { server_id } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_delete_mcp_server(&s, server_id).await;
            });
        }
        AppCommand::ImportZedTheme { json } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Themes, async move {
                handle_import_zed_theme(&s, json).await;
            });
        }
        AppCommand::RequestCostSummary { period } => {
            state.dispatch_cost_summary(period);
        }
        AppCommand::RebindGlobalShortcut { shortcut } => {
            let s = Arc::clone(state);
            let daemon = Arc::clone(&state.hotkey_daemon);
            tokio::spawn(async move {
                let fallback_shortcut = shortcut.clone();
                let status = tokio::task::spawn_blocking(move || match daemon.lock() {
                    Ok(mut guard) => guard.apply_quick_ask_shortcut(&shortcut),
                    Err(_) => shale_core::GlobalHotkeyStatus {
                        state: shale_core::GlobalHotkeyState::Error,
                        backend: "Global Hotkey".into(),
                        shortcut,
                        portal_trigger_description: None,
                        diagnostic: Some("Global hotkey daemon lock was poisoned.".into()),
                        fallback_instructions: None,
                    },
                })
                .await
                .unwrap_or_else(|_| shale_core::GlobalHotkeyStatus {
                    state: shale_core::GlobalHotkeyState::Error,
                    backend: "Global Hotkey".into(),
                    shortcut: fallback_shortcut,
                    portal_trigger_description: None,
                    diagnostic: Some("Hotkey rebind task failed.".into()),
                    fallback_instructions: None,
                });
                s.emit(CoreEvent::GlobalHotkeyStatusUpdated { status });
            });
        }
        AppCommand::RefreshGlobalHotkeyStatus => {
            let s = Arc::clone(state);
            let daemon = Arc::clone(&state.hotkey_daemon);
            tokio::spawn(async move {
                let store = Arc::clone(&s.store);
                let status = tokio::task::spawn_blocking(move || {
                    let configured = store
                        .get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
                        .ok()
                        .flatten()
                        .map(|p| p.global_quick_ask_shortcut)
                        .unwrap_or_else(|| shale_core::DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.into());
                    match daemon.lock() {
                        Ok(mut guard) => {
                            if matches!(guard.state(), crate::hotkey::DaemonState::Idle) {
                                guard.apply_quick_ask_shortcut(&configured)
                            } else {
                                guard.status_snapshot(
                                    crate::hotkey::QUICK_ASK_SHORTCUT_ID,
                                    &configured,
                                )
                            }
                        }
                        Err(_) => shale_core::GlobalHotkeyStatus {
                            state: shale_core::GlobalHotkeyState::Error,
                            backend: "Global Hotkey".into(),
                            shortcut: configured,
                            portal_trigger_description: None,
                            diagnostic: Some("Global hotkey daemon lock was poisoned.".into()),
                            fallback_instructions: None,
                        },
                    }
                })
                .await
                .unwrap_or_else(|_| shale_core::GlobalHotkeyStatus {
                    state: shale_core::GlobalHotkeyState::Error,
                    backend: "Global Hotkey".into(),
                    shortcut: shale_core::DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.into(),
                    portal_trigger_description: None,
                    diagnostic: Some("Hotkey status task failed.".into()),
                    fallback_instructions: None,
                });
                s.emit(CoreEvent::GlobalHotkeyStatusUpdated { status });
            });
        }
        AppCommand::SyncWindowState => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                if s.shutdown.is_cancelled() {
                    return;
                }
                let store = Arc::clone(&s.store);
                let snapshot = tokio::task::spawn_blocking(move || {
                    let conversations = store.list_conversations().unwrap_or_default();
                    let folders = store.list_folders().unwrap_or_default();
                    let preferences = store
                        .get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    let presets = store.list_presets().unwrap_or_default();
                    let active_preset_id = store
                        .get_setting(ACTIVE_PRESET_SETTING_KEY)
                        .ok()
                        .flatten()
                        .and_then(|raw| raw.parse::<PresetId>().ok());
                    let themes = store
                        .get_setting_json::<Vec<shale_core::ShaleThemeTokens>>(
                            IMPORTED_THEMES_SETTING_KEY,
                        )
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    (
                        conversations,
                        folders,
                        preferences,
                        presets,
                        active_preset_id,
                        themes,
                    )
                })
                .await;
                if let Ok((
                    conversations,
                    folders,
                    mut preferences,
                    presets,
                    active_preset_id,
                    themes,
                )) = snapshot
                {
                    if s.shutdown.is_cancelled() {
                        return;
                    }
                    preferences.sanitize();
                    s.emit(CoreEvent::ConversationsLoaded {
                        conversations,
                        folders,
                    });
                    s.emit(CoreEvent::PreferencesLoaded { preferences });
                    s.emit(CoreEvent::PresetsUpdated {
                        presets,
                        active_preset_id,
                    });
                    if !themes.is_empty() {
                        s.emit(CoreEvent::ThemesImported { themes });
                    }
                }
                if s.shutdown.is_cancelled() {
                    return;
                }

                // Emit current model catalogs (built-in / provider-kind and custom per-provider).
                let kind_models: Vec<(ProviderKind, Vec<ModelInfo>)> = s
                    .model_catalog
                    .lock()
                    .map(|m| m.iter().map(|(&k, v)| (k, v.clone())).collect())
                    .unwrap_or_default();
                for (provider, models) in kind_models {
                    s.emit(CoreEvent::ModelsUpdated {
                        provider_id: None,
                        provider,
                        models,
                    });
                }
                let provider_models: Vec<(ProviderId, Vec<ModelInfo>)> = s
                    .model_catalog_by_provider
                    .lock()
                    .map(|m| m.iter().map(|(&id, v)| (id, v.clone())).collect())
                    .unwrap_or_default();
                for (provider_id, models) in provider_models {
                    let provider = models
                        .first()
                        .map_or(ProviderKind::OpenAiCompatible, |m| m.provider_kind);
                    s.emit(CoreEvent::ModelsUpdated {
                        provider_id: Some(provider_id),
                        provider,
                        models,
                    });
                }

                // Emit providers, knowledge folders, MCP servers, and cost summary.
                s.emit_providers_updated().await;
                if s.shutdown.is_cancelled() {
                    return;
                }
                s.emit_knowledge_folders_updated().await;
                if s.shutdown.is_cancelled() {
                    return;
                }
                s.emit_mcp_snapshot();
                s.emit_cost_summary().await;
            });
        }
        AppCommand::CompactBranch {
            conversation_id,
            pivot_message_id,
            provider_id,
            provider,
            model_id,
            params,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Conversation(conversation_id), async move {
                handle_compact_branch(
                    &s,
                    conversation_id,
                    pivot_message_id,
                    provider_id,
                    provider,
                    model_id,
                    params,
                )
                .await;
            });
        }
        AppCommand::RegenerateTitle {
            conversation_id,
            provider_id,
            provider,
            model_id,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Conversation(conversation_id), async move {
                handle_regenerate_title(&s, conversation_id, provider_id, provider, model_id).await;
            });
        }
        AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd,
            warning_pct,
            confirm_over_budget,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Preferences, async move {
                handle_update_monthly_budget(
                    &s,
                    monthly_budget_usd,
                    warning_pct,
                    confirm_over_budget,
                )
                .await;
            });
        }
    }
}

async fn handle_select_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    selection_seq: u64,
) {
    if state.current_selection_seq() != selection_seq {
        return;
    }

    // Flush dirty buffered tokens from any active stream before reading SQLite so
    // switching away never risks losing up to 500 ms of streamed content.
    state.flush_dirty_active_streams().await;

    if state.current_selection_seq() != selection_seq {
        return;
    }

    let pre_load_terminal_seq = state.current_terminal_seq();
    if let Some(tree) = state.cached_tree_clone(conversation_id) {
        state.overlay_and_emit_selected_conversation(
            tree,
            conversation_id,
            selection_seq,
            pre_load_terminal_seq,
        );
        return;
    }

    let epoch = state.tree_cache_epoch();
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.load_tree(conversation_id)).await {
        Ok(Ok(tree)) => {
            state.cache_tree_if_fresh(tree.clone(), epoch);
            state.overlay_and_emit_selected_conversation(
                tree,
                conversation_id,
                selection_seq,
                pre_load_terminal_seq,
            );
        }
        Ok(Err(shale_store::StoreError::NotFound { .. }))
            if state.is_conversation_deleted(conversation_id) => {}
        Ok(Err(err)) => {
            if state.current_selection_seq() == selection_seq {
                state.notify(
                    NotificationLevel::Error,
                    "Load Failed",
                    format!("Could not load conversation: {err}"),
                );
            }
        }
        Err(err) => tracing::error!(error = %err, "load_tree panicked"),
    }
}

async fn handle_create_conversation(state: &Arc<EngineState>, conv: Conversation) {
    let epoch = state.tree_cache_epoch();
    let store = Arc::clone(&state.store);
    let conv_id = conv.id;
    let conv_clone = conv.clone();
    match tokio::task::spawn_blocking(move || store.create_conversation(&conv_clone)).await {
        Ok(Ok(())) => {
            let tree = ConversationTree::new(conv);
            state.cache_tree_if_fresh(tree.clone(), epoch);
            state.emit(CoreEvent::ConversationLoaded {
                tree: Box::new(tree),
            });
            state.emit_conversation_summary_updated(conv_id).await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Create Failed",
                format!("Could not create conversation: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "create conversation panicked"),
    }
}

async fn handle_rename_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    title: String,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.upsert_manual_conversation_title(conversation_id, &title)
    })
    .await
    {
        Ok(Ok(conversation)) => {
            state.mark_manually_renamed(conversation_id);
            state.clear_conversation_deleted(conversation_id);
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Rename Failed",
                format!("Could not rename conversation: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "rename task panicked"),
    }
}

async fn handle_delete_conversation(state: &Arc<EngineState>, conversation_id: ConversationId) {
    state
        .cancel_and_drain_conversation_stream(conversation_id, None, true, "conversation deleted")
        .await;
    state.invalidate_cached_tree(conversation_id);

    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.delete_conversation_returning_usage(conversation_id)
    })
    .await
    {
        Ok(Ok((_deleted, removed_usage))) => {
            state.invalidate_cached_tree(conversation_id);
            state.clear_manually_renamed(conversation_id);
            state.emit(CoreEvent::ConversationDeleted { conversation_id });
            state.remove_incremental_cost(&removed_usage).await;
        }
        Ok(Err(err)) => {
            state.clear_conversation_deleted(conversation_id);
            state.notify(
                NotificationLevel::Error,
                "Delete Failed",
                format!("Could not delete conversation: {err}"),
            );
        }
        Err(err) => {
            state.clear_conversation_deleted(conversation_id);
            tracing::error!(error = %err, "delete task panicked");
        }
    }
}

async fn handle_pin_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    pinned: bool,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        match store.set_conversation_pinned(conversation_id, pinned) {
            Ok(()) => {}
            Err(shale_store::StoreError::NotFound { .. }) => {
                let mut conv = Conversation::new("New Chat");
                conv.id = conversation_id;
                conv.pinned = pinned;
                store.create_conversation(&conv)?;
            }
            Err(err) => return Err(err),
        }
        store.get_conversation(conversation_id)
    })
    .await
    {
        Ok(Ok(conversation)) => {
            state.clear_conversation_deleted(conversation_id);
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Pin Failed",
                format!("Could not update pin state: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "pin task panicked"),
    }
}

async fn handle_switch_branch(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    delta: isize,
) {
    state
        .cancel_and_drain_conversation_stream(conversation_id, None, false, "branch switched")
        .await;

    let (cached, epoch) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        let leaf = tree.switch_sibling(message_id, delta)?;
        store.set_active_leaf(conversation_id, Some(leaf))?;
        Ok::<_, shale_store::StoreError>(tree)
    })
    .await
    {
        Ok(Ok(tree)) => {
            state.cache_tree_if_fresh(tree.clone(), epoch);
            let conv = tree.conversation().clone();
            state.emit(CoreEvent::ConversationUpdated { conversation: conv });
            state.emit(CoreEvent::ConversationLoaded {
                tree: Box::new(tree),
            });
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Warning,
                "Branch Switch Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "switch_branch panicked"),
    }
}

async fn handle_select_branch_node(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
) {
    state
        .cancel_and_drain_conversation_stream(conversation_id, None, false, "branch switched")
        .await;

    let (cached, epoch) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        let leaf = tree.switch_to_branch(message_id)?;
        store.set_active_leaf(conversation_id, Some(leaf))?;
        Ok::<_, shale_store::StoreError>(tree)
    })
    .await
    {
        Ok(Ok(tree)) => {
            state.cache_tree_if_fresh(tree.clone(), epoch);
            let conv = tree.conversation().clone();
            state.emit(CoreEvent::ConversationUpdated { conversation: conv });
            state.emit(CoreEvent::ConversationLoaded {
                tree: Box::new(tree),
            });
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Warning,
                "Branch Selection Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "select_branch_node panicked"),
    }
}

async fn handle_fork_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    pivot_message_id: MessageId,
    new_title: Option<String>,
) {
    state.flush_dirty_active_streams().await;
    let epoch = state.tree_cache_epoch();
    let cached = state.cached_tree_clone(conversation_id);
    let store = Arc::clone(&state.store);
    let state_for_overlay = Arc::clone(state);
    match tokio::task::spawn_blocking(move || {
        let (mut tree, loaded_from_store) = match cached {
            Some(tree) => (tree, false),
            None => (store.load_tree(conversation_id)?, true),
        };
        let source_for_cache = loaded_from_store.then(|| tree.clone());
        state_for_overlay.overlay_live_stream_onto_tree(conversation_id, &mut tree);
        let title = new_title.unwrap_or_else(|| format!("{} (Fork)", tree.conversation().title));
        let mut forked = tree.fork_from(pivot_message_id, title)?;
        let in_progress_ids: Vec<MessageId> = forked
            .all_messages()
            .filter(|m| m.status.is_in_progress())
            .map(|m| m.id)
            .collect();
        for mid in in_progress_ids {
            if let Some(msg) = forked.get_mut(mid) {
                msg.status = MessageStatus::Cancelled;
            }
        }
        store.save_tree(&forked)?;
        Ok::<_, shale_store::StoreError>((source_for_cache, forked))
    })
    .await
    {
        Ok(Ok((source_for_cache, forked))) => {
            let forked_id = forked.conversation().id;
            if let Some(source) = source_for_cache {
                state.cache_tree_if_fresh(source, epoch);
            }
            state.cache_tree_if_fresh(forked.clone(), epoch);
            state.emit(CoreEvent::ConversationLoaded {
                tree: Box::new(forked),
            });
            state.emit_conversation_summary_updated(forked_id).await;
        }
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Fork Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "fork task panicked"),
    }
}

async fn handle_save_provider_config(state: &Arc<EngineState>, mut config: ProviderConfig) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let existing = store.list_provider_configs()?;
        // Only coalesce onto a seeded singleton default row when the caller passed
        // a freshly generated ProviderId with the built-in default display name and
        // default keychain account; distinct presets/custom instances preserve their ID.
        if !existing.iter().any(|c| c.id == config.id)
            && config.display_name == config.kind.display_name()
            && config.keychain_account == config.kind.default_keychain_account()
            && let Some(matched) = existing.iter().find(|c| {
                c.kind == config.kind
                    && c.display_name == config.kind.display_name()
                    && c.keychain_account == config.kind.default_keychain_account()
            })
        {
            config.id = matched.id;
        }
        store.upsert_provider_config(&config)
    })
    .await
    {
        Ok(Ok(())) => {
            state.invalidate_provider_cache();
            state.emit_providers_updated().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Provider Save Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "save provider task panicked"),
    }
}

async fn handle_save_api_key(
    state: &Arc<EngineState>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    account: String,
    api_key: SecretKey,
) {
    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    match tokio::task::spawn_blocking(move || {
        let (resolved_account, label) =
            resolve_api_key_target(&store, provider_id, provider, account);
        secrets.set(&resolved_account, &api_key)?;
        Ok::<_, shale_core::CoreError>(label)
    })
    .await
    {
        Ok(Ok(label)) => {
            state.invalidate_provider_cache();
            state.emit_providers_updated().await;
            state.notify(
                NotificationLevel::Success,
                "API Key Saved",
                format!("Stored credential for {label} in secret store."),
            );
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Keychain Error",
                format!(
                    "Could not store credential for {}: {err}",
                    provider.display_name()
                ),
            );
        }
        Err(err) => tracing::error!(error = %err, "save api key task panicked"),
    }
}

async fn handle_delete_api_key(
    state: &Arc<EngineState>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    account: String,
) {
    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    match tokio::task::spawn_blocking(move || {
        let (resolved_account, label) =
            resolve_api_key_target(&store, provider_id, provider, account);
        secrets.delete(&resolved_account)?;
        Ok::<_, shale_core::CoreError>(label)
    })
    .await
    {
        Ok(Ok(label)) => {
            state.invalidate_provider_cache();
            state.emit_providers_updated().await;
            state.notify(
                NotificationLevel::Info,
                "API Key Removed",
                format!("Removed credential for {label} from secret store."),
            );
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Keychain Error",
                format!("Could not remove credential: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "delete api key task panicked"),
    }
}

fn resolve_api_key_target(
    store: &Store,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    account: String,
) -> (String, String) {
    if let Some(pid) = provider_id
        && let Ok(configs) = store.list_provider_configs()
        && let Some(cfg) = configs.into_iter().find(|c| c.id == pid)
    {
        let acct = if account.trim().is_empty() {
            cfg.keychain_account
        } else {
            account
        };
        return (acct, cfg.display_name);
    }
    let acct = if account.trim().is_empty() {
        provider.default_keychain_account().to_owned()
    } else {
        account
    };
    (acct, provider.display_name().to_owned())
}

async fn handle_select_preset(state: &Arc<EngineState>, preset_id: PresetId) {
    let store = Arc::clone(&state.store);
    let id_str = preset_id.to_string();
    match tokio::task::spawn_blocking(move || store.set_setting(ACTIVE_PRESET_SETTING_KEY, &id_str))
        .await
    {
        Ok(Ok(())) => state.emit_presets_updated().await,
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Preset Error", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "select preset panicked"),
    }
}

async fn handle_delete_mcp_server(state: &Arc<EngineState>, server_id: String) {
    let store = Arc::clone(&state.store);
    let sid = server_id.clone();
    match tokio::task::spawn_blocking(move || store.delete_mcp_server(&sid)).await {
        Ok(Ok(_)) => {
            state.mcp.remove_server(&server_id).await;
            prune_saved_always_allow_for_server(state, &server_id).await;
            state.emit_mcp_snapshot();
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "MCP Delete Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "delete mcp server panicked"),
    }
}

fn dispatch_stop_generation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: Option<MessageId>,
) {
    let cancelled_stream = state.cancel_conversation_stream(conversation_id, message_id);
    state
        .mcp
        .cancel_pending_for_conversation(conversation_id, "generation stopped");

    if cancelled_stream {
        return;
    }

    // Reconcile any orphaned Streaming/Pending rows in SQLite off the command loop.
    let s = Arc::clone(state);
    state.enqueue_conversation_task(conversation_id, async move {
        reconcile_orphaned_streaming_messages(&s, conversation_id, message_id).await;
    });
}

fn dispatch_stop_arena(state: &Arc<EngineState>, session_id: ArenaSessionId) {
    state.cancel_arena_session(session_id);
}

async fn reconcile_orphaned_streaming_messages(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: Option<MessageId>,
) {
    // If a live stream is currently registered for this conversation, let it finish cleanly.
    if state.cancel_conversation_stream(conversation_id, message_id) {
        return;
    }

    let (cached, epoch) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let mut updated = Vec::new();
        let mut tree = match cached {
            Some(tree) => tree,
            None => match store.load_tree(conversation_id) {
                Ok(tree) => tree,
                Err(shale_store::StoreError::NotFound { .. }) => return Ok((None, updated)),
                Err(err) => return Err(err),
            },
        };
        let matching_ids: Vec<MessageId> = tree
            .all_messages()
            .filter(|msg| {
                let matches_target = message_id.is_none_or(|target| target == msg.id);
                matches_target && msg.status.is_in_progress()
            })
            .map(|msg| msg.id)
            .collect();
        for mid in matching_ids {
            store.update_message_status(mid, &MessageStatus::Cancelled)?;
            if let Some(msg) = tree.get_mut(mid) {
                msg.status = MessageStatus::Cancelled;
                updated.push((msg.id, msg.usage, msg.latency));
            }
        }
        Ok::<_, shale_store::StoreError>((Some(tree), updated))
    })
    .await
    {
        Ok(Ok((maybe_tree, reconciled))) => {
            if let Some(tree) = maybe_tree {
                state.cache_tree_if_fresh(tree, epoch);
            }
            for (mid, usage, latency) in reconciled {
                state.emit(CoreEvent::StreamFinished {
                    conversation_id,
                    message_id: mid,
                    usage,
                    latency,
                    status: MessageStatus::Cancelled,
                });
            }
        }
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to reconcile interrupted messages", err);
        }
        Err(err) => {
            state.report_persistence_error("Interrupted message reconciliation task failed", err);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_send_message(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    parent_id: Option<MessageId>,
    content: String,
    attachments: Vec<Attachment>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    params: ModelParams,
    use_knowledge: bool,
) {
    state
        .cancel_and_drain_conversation_stream(
            conversation_id,
            None,
            false,
            "superseded by new message",
        )
        .await;

    let (cached, epoch) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    let content_clone = content.clone();
    let model_clone = model_id.clone();
    let auto_title_enabled = state.current_preferences().auto_title_mode != AutoTitleMode::Off
        && !state.is_manually_renamed(conversation_id);

    let prep = tokio::task::spawn_blocking(move || {
        let (mut tree, created_conversation) = match cached {
            Some(tree) => (tree, false),
            None => match store.load_tree(conversation_id) {
                Ok(tree) => (tree, false),
                Err(shale_store::StoreError::NotFound { .. }) => {
                    let title = if auto_title_enabled {
                        derive_conversation_title(&content_clone)
                            .unwrap_or_else(|| "New Chat".into())
                    } else {
                        "New Chat".into()
                    };
                    let mut conv = Conversation::new(title);
                    conv.id = conversation_id;
                    store.create_conversation(&conv)?;
                    (ConversationTree::new(conv), true)
                }
                Err(err) => return Err(err),
            },
        };
        if !created_conversation {
            reconcile_tree_in_progress_messages(&store, &mut tree)?;
        }
        let effective_parent = if created_conversation {
            None
        } else {
            parent_id.or(tree.conversation().active_leaf)
        };

        let mut user_msg = Message::user(conversation_id, effective_parent, content_clone);
        user_msg.attachments = attachments;
        let user_id = tree.insert_message(user_msg.clone())?;
        store.insert_message(&user_msg)?;

        // Auto-title brand new conversations from the first user prompt without
        // ever overwriting a durably marked manual title (even one matching a
        // fallback label such as "New Chat" after in-memory FIFO eviction).
        let mut conversations_changed = created_conversation;
        let mut manual_title_preserved = false;
        let existing_title = tree.conversation().title.trim();
        if auto_title_enabled
            && (existing_title.is_empty()
                || existing_title.eq_ignore_ascii_case("new chat")
                || existing_title.eq_ignore_ascii_case(FALLBACK_CONVERSATION_TITLE))
            && let Some(derived) = derive_conversation_title(&user_msg.content)
        {
            if store.auto_rename_conversation_if_not_manual(conversation_id, &derived)? {
                tree.conversation_mut().title = derived;
                conversations_changed = true;
            } else {
                manual_title_preserved = true;
            }
        }

        // Snapshot prompt history BEFORE appending the empty assistant placeholder.
        let history: Vec<Message> = tree.active_path(user_id).into_iter().cloned().collect();

        let assistant_msg = Message::assistant(
            conversation_id,
            Some(user_id),
            provider,
            model_clone,
            "",
            MessageStatus::Streaming,
        );
        let assistant_id = tree.insert_message(assistant_msg.clone())?;
        store.insert_message(&assistant_msg)?;
        store.set_active_leaf(conversation_id, Some(assistant_id))?;

        Ok::<_, shale_store::StoreError>((
            tree,
            user_msg,
            assistant_msg,
            history,
            conversations_changed,
            manual_title_preserved,
        ))
    })
    .await;

    let (tree, user_msg, assistant_msg, history, conversations_changed, manual_title_preserved) =
        match prep {
            Ok(Ok(tuple)) => tuple,
            Ok(Err(err)) => {
                state.notify(
                    NotificationLevel::Error,
                    "Send Failed",
                    format!("Could not save message: {err}"),
                );
                return;
            }
            Err(err) => {
                tracing::error!(error = %err, "send_message preparation panicked");
                return;
            }
        };

    if manual_title_preserved {
        state.mark_manually_renamed(conversation_id);
    }

    state.clear_conversation_deleted(conversation_id);
    let conv = tree.conversation().clone();
    state.cache_tree_if_fresh(tree, epoch);
    state.emit(CoreEvent::MessageAdded {
        conversation_id,
        message: Box::new(user_msg),
    });
    state.emit(CoreEvent::MessageAdded {
        conversation_id,
        message: Box::new(assistant_msg.clone()),
    });
    state.emit(CoreEvent::ConversationUpdated { conversation: conv });

    spawn_assistant_stream(
        Arc::clone(state),
        conversation_id,
        assistant_msg,
        history,
        provider_id,
        provider,
        model_id,
        params,
        use_knowledge,
    );

    if conversations_changed {
        state
            .emit_conversation_summary_updated(conversation_id)
            .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_edit_and_branch(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    target_message_id: MessageId,
    new_content: String,
    attachments: Vec<Attachment>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    params: ModelParams,
    use_knowledge: bool,
) {
    state
        .cancel_and_drain_conversation_stream(
            conversation_id,
            None,
            false,
            "superseded by edit and branch",
        )
        .await;

    let (cached, epoch) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    let model_clone = model_id.clone();

    let prep = tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        reconcile_tree_in_progress_messages(&store, &mut tree)?;
        let branched_id = tree.edit_and_branch(target_message_id, new_content, attachments)?;
        let branched_msg = tree.get(branched_id).cloned().ok_or_else(|| {
            shale_store::StoreError::from(shale_core::CoreError::MessageNotFound(branched_id))
        })?;
        store.insert_message(&branched_msg)?;

        let history: Vec<Message> = tree.active_path(branched_id).into_iter().cloned().collect();

        let assistant_msg = Message::assistant(
            conversation_id,
            Some(branched_id),
            provider,
            model_clone,
            "",
            MessageStatus::Streaming,
        );
        let assistant_id = tree.insert_message(assistant_msg.clone())?;
        store.insert_message(&assistant_msg)?;
        store.set_active_leaf(conversation_id, Some(assistant_id))?;

        Ok::<_, shale_store::StoreError>((tree, assistant_msg, history))
    })
    .await;

    let (tree, assistant_msg, history) = match prep {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Edit & Branch Failed",
                format!("{err}"),
            );
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "edit_and_branch preparation panicked");
            return;
        }
    };

    state.cache_tree_if_fresh(tree.clone(), epoch);
    state.emit(CoreEvent::ConversationUpdated {
        conversation: tree.conversation().clone(),
    });
    state.emit(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });

    spawn_assistant_stream(
        Arc::clone(state),
        conversation_id,
        assistant_msg,
        history,
        provider_id,
        provider,
        model_id,
        params,
        use_knowledge,
    );
}

#[allow(clippy::too_many_arguments)]
async fn handle_regenerate(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    assistant_message_id: MessageId,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    params: ModelParams,
    use_knowledge: bool,
) {
    state
        .cancel_and_drain_conversation_stream(
            conversation_id,
            None,
            false,
            "superseded by regenerate",
        )
        .await;

    let (cached, epoch) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    let model_clone = model_id.clone();

    let prep = tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        reconcile_tree_in_progress_messages(&store, &mut tree)?;
        let target = tree.get(assistant_message_id).ok_or_else(|| {
            shale_store::StoreError::from(shale_core::CoreError::MessageNotFound(
                assistant_message_id,
            ))
        })?;
        let parent_id = target.parent_id;

        let history: Vec<Message> = match parent_id {
            Some(pid) => tree.active_path(pid).into_iter().cloned().collect(),
            None => Vec::new(),
        };

        let assistant_msg = Message::assistant(
            conversation_id,
            parent_id,
            provider,
            model_clone,
            "",
            MessageStatus::Streaming,
        );
        let assistant_id = tree.insert_message(assistant_msg.clone())?;
        store.insert_message(&assistant_msg)?;
        store.set_active_leaf(conversation_id, Some(assistant_id))?;

        Ok::<_, shale_store::StoreError>((tree, assistant_msg, history))
    })
    .await;

    let (tree, assistant_msg, history) = match prep {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Regenerate Failed",
                format!("{err}"),
            );
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "regenerate preparation panicked");
            return;
        }
    };

    state.cache_tree_if_fresh(tree.clone(), epoch);
    state.emit(CoreEvent::ConversationUpdated {
        conversation: tree.conversation().clone(),
    });
    state.emit(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });

    spawn_assistant_stream(
        Arc::clone(state),
        conversation_id,
        assistant_msg,
        history,
        provider_id,
        provider,
        model_id,
        params,
        use_knowledge,
    );
}

#[allow(clippy::too_many_arguments)]
fn spawn_assistant_stream(
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    mut assistant_msg: Message,
    mut history: Vec<Message>,
    provider_id: Option<ProviderId>,
    provider_kind: ProviderKind,
    model_id: String,
    mut params: ModelParams,
    use_knowledge: bool,
) {
    let message_id = assistant_msg.id;
    let cancel = state.shutdown.child_token();
    let (done_tx, _done_rx) = watch::channel(false);
    let suppress_events = Arc::new(AtomicBool::new(false));
    let persist_lock = Arc::new(AsyncMutex::new(()));

    state.register_conversation_stream(
        conversation_id,
        message_id,
        cancel.clone(),
        done_tx.clone(),
        Arc::clone(&suppress_events),
        Arc::clone(&persist_lock),
    );

    tokio::spawn(async move {
        let _stream_guard = ActiveStreamGuard {
            state: Arc::clone(&state),
            conversation_id,
            message_id,
            done_tx,
        };

        let overall_started = Instant::now();
        let mut first_token_ms: Option<u64> = None;
        let mut total_usage: Option<TokenUsage> = None;
        let mut checkpoint_error_reported = false;

        if cancel.is_cancelled() {
            finalize_cancelled(
                &state,
                &mut assistant_msg,
                total_usage,
                first_token_ms,
                overall_started,
                &suppress_events,
                &persist_lock,
            )
            .await;
            return;
        }

        let (resolved_cfg, client) = match state
            .resolve_provider_client(provider_id, provider_kind)
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                if cancel.is_cancelled() {
                    finalize_cancelled(
                        &state,
                        &mut assistant_msg,
                        total_usage,
                        first_token_ms,
                        overall_started,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                } else {
                    persist_and_emit_stream_error(
                        &state,
                        &mut assistant_msg,
                        err,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                }
                return;
            }
        };

        // Optional Local Knowledge RAG retrieval: search enabled folders using
        // configured semantic embeddings when available (with automatic lexical
        // BM25 + feature-hashed fallback), inject prompt-injection-hardened
        // `<retrieved_document>` citations into the system prompt, and emit
        // `KnowledgeCitationsLoaded`.
        if use_knowledge
            && let Some(query_text) = history
                .iter()
                .rev()
                .find(|m| m.role == Role::User)
                .map(|m| m.content.clone())
            && !query_text.trim().is_empty()
        {
            let store_check = Arc::clone(&state.store);
            let has_enabled_chunks =
                tokio::task::spawn_blocking(move || store_check.has_enabled_knowledge_chunks(None))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(false);

            if has_enabled_chunks {
                let semantic_query: Option<(String, Vec<f32>)> = if let Some(client) =
                    resolve_knowledge_embedder(&state).await
                {
                    let store_sem = Arc::clone(&state.store);
                    let model_id_check = client.model_id().to_owned();
                    let has_matching_semantic = tokio::task::spawn_blocking(move || {
                        store_sem.has_enabled_semantic_chunks(None, &model_id_check)
                    })
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(false);

                    if has_matching_semantic {
                        let query_slice = [query_text.as_str()];
                        let embed_outcome = tokio::select! {
                            biased;
                            () = cancel.cancelled() => None,
                            res = client.embed(&query_slice) => Some(res),
                        };
                        if cancel.is_cancelled() {
                            finalize_cancelled(
                                &state,
                                &mut assistant_msg,
                                total_usage,
                                first_token_ms,
                                overall_started,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                            return;
                        }
                        match embed_outcome {
                            Some(Ok(mut vecs)) if vecs.len() == 1 => {
                                Some((client.model_id().to_owned(), vecs.remove(0)))
                            }
                            Some(Ok(_)) => {
                                tracing::warn!(
                                    model = client.model_id(),
                                    "semantic embedding endpoint returned unexpected batch size; falling back to lexical RAG"
                                );
                                None
                            }
                            Some(Err(err)) => {
                                tracing::warn!(
                                    model = client.model_id(),
                                    error = %err,
                                    "semantic query embedding failed; falling back to lexical RAG"
                                );
                                None
                            }
                            None => None,
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                let store = Arc::clone(&state.store);
                match tokio::task::spawn_blocking(move || {
                    let sem_ref = semantic_query
                        .as_ref()
                        .map(|(model, vec)| (model.as_str(), vec.as_slice()));
                    store.query_knowledge_with_semantic_vector(
                        None,
                        &query_text,
                        DEFAULT_KNOWLEDGE_TOP_K,
                        sem_ref,
                    )
                })
                .await
                {
                    Ok(Ok(search_res)) if !search_res.passages.is_empty() => {
                        let cited_block = format_cited_context(
                            &search_res.passages,
                            DEFAULT_KNOWLEDGE_CONTEXT_CHARS,
                        );
                        if !cited_block.is_empty() {
                            match &mut params.system_prompt {
                                Some(existing) if !existing.trim().is_empty() => {
                                    existing.push_str("\n\n");
                                    existing.push_str(&cited_block);
                                }
                                _ => {
                                    params.system_prompt = Some(cited_block);
                                }
                            }
                        }
                        if !suppress_events.load(Ordering::SeqCst)
                            && !state.is_conversation_deleted(conversation_id)
                        {
                            let citations: Vec<KnowledgeCitation> = search_res
                                .passages
                                .into_iter()
                                .map(cited_passage_to_citation)
                                .collect();
                            state.emit(CoreEvent::KnowledgeCitationsLoaded {
                                conversation_id,
                                message_id,
                                citations,
                            });
                        }
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(error = %err, "local knowledge RAG query failed; continuing without citations");
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "local knowledge RAG query task panicked");
                    }
                }
            }
        }

        let effective_provider_id = Some(resolved_cfg.id);
        let mut replay_state: HashMap<String, Value> = HashMap::new();
        let mut last_persist = Instant::now();
        let max_rounds = state.config.max_tool_rounds.max(1);
        let tool_output_budget = state.config.tool_output_budget.unwrap_or_else(|| {
            ToolOutputBudget::for_context_window(state.cached_context_window(
                effective_provider_id,
                provider_kind,
                &model_id,
            ))
        });

        for round in 0..max_rounds {
            if cancel.is_cancelled() {
                finalize_cancelled(
                    &state,
                    &mut assistant_msg,
                    total_usage,
                    first_token_ms,
                    overall_started,
                    &suppress_events,
                    &persist_lock,
                )
                .await;
                return;
            }

            let mut req_history = history.clone();
            let budget_report = apply_tool_output_budget(&mut req_history, tool_output_budget);
            if budget_report.outputs_truncated > 0 || budget_report.outputs_omitted > 0 {
                tracing::debug!(
                    round,
                    outputs_seen = budget_report.outputs_seen,
                    outputs_truncated = budget_report.outputs_truncated,
                    outputs_omitted = budget_report.outputs_omitted,
                    original_bytes = budget_report.original_bytes,
                    kept_bytes = budget_report.kept_bytes,
                    per_call_budget = tool_output_budget.per_call_bytes,
                    total_budget = tool_output_budget.total_bytes,
                    "applied model-facing tool output budget"
                );
            }

            let tools = state.mcp.tools();
            let chat_req = ChatRequest::new(model_id.clone(), req_history, params.clone())
                .with_tools(tools)
                .with_replay_state(replay_state.clone())
                .with_discovered_max_output_tokens(state.cached_max_output_tokens(
                    effective_provider_id,
                    provider_kind,
                    &model_id,
                ));

            let round_started = Instant::now();
            let part_stream = match client.stream_chat(chat_req.clone(), cancel.clone()).await {
                Ok(s) => s,
                Err(ProviderError::Cancelled) => {
                    finalize_cancelled(
                        &state,
                        &mut assistant_msg,
                        total_usage,
                        first_token_ms,
                        overall_started,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                    return;
                }
                Err(err) => {
                    if cancel.is_cancelled() {
                        finalize_cancelled(
                            &state,
                            &mut assistant_msg,
                            total_usage,
                            first_token_ms,
                            overall_started,
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                    } else {
                        persist_and_emit_stream_error(
                            &state,
                            &mut assistant_msg,
                            err.to_string(),
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                    }
                    return;
                }
            };

            let coalesce_cfg = CoalesceConfig::new(provider_kind, &model_id)
                .with_window(state.config.coalesce_window)
                .with_pricing(state.cached_pricing(effective_provider_id, provider_kind, &model_id))
                .with_started_at(round_started);
            let mut stream = coalesce_stream(part_stream, coalesce_cfg);

            let mut round_text = String::new();
            let mut round_reasoning = String::new();
            let mut pending_calls: Vec<(String, String, Value, Option<Value>)> = Vec::new();
            let mut round_usage: Option<TokenUsage> = None;
            let mut round_finish: Option<FinishReason> = None;

            if round > 0
                && !assistant_msg.content.is_empty()
                && !assistant_msg.content.ends_with('\n')
            {
                assistant_msg.content.push_str("\n\n");
                state.record_stream_delta_and_emit(
                    conversation_id,
                    message_id,
                    "\n\n".to_owned(),
                    None,
                );
            }
            let round_content_start = assistant_msg.content.len();

            loop {
                let item = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    next_item = stream.next() => match next_item {
                        Some(item) => item,
                        None => break,
                    },
                };
                match item {
                    Ok(CoalescedEvent::Delta(delta)) => {
                        if first_token_ms.is_none()
                            && (!delta.text.is_empty()
                                || delta.reasoning.as_deref().is_some_and(|r| !r.is_empty()))
                        {
                            first_token_ms = Some(overall_started.elapsed().as_millis() as u64);
                        }
                        if !delta.text.is_empty() {
                            round_text.push_str(&delta.text);
                            assistant_msg.content.push_str(&delta.text);
                        }
                        if let Some(ref r) = delta.reasoning
                            && !r.is_empty()
                        {
                            round_reasoning.push_str(r);
                            assistant_msg
                                .reasoning
                                .get_or_insert_with(String::new)
                                .push_str(r);
                        }

                        state.record_stream_delta_and_emit(
                            conversation_id,
                            message_id,
                            delta.text,
                            delta.reasoning,
                        );

                        if last_persist.elapsed() >= state.config.stream_persist_interval
                            && !suppress_events.load(Ordering::SeqCst)
                            && !state.is_conversation_deleted(conversation_id)
                        {
                            let _persist_guard = persist_lock.lock().await;
                            if !suppress_events.load(Ordering::SeqCst)
                                && !state.is_conversation_deleted(conversation_id)
                                && let Some((persisted_content_len, persisted_reasoning_len)) =
                                    state.stream_persisted_lengths(conversation_id, message_id)
                            {
                                let content_len = assistant_msg.content.len();
                                let reasoning_len =
                                    assistant_msg.reasoning.as_deref().map_or(0, str::len);
                                if content_len > persisted_content_len
                                    || reasoning_len > persisted_reasoning_len
                                {
                                    let store = Arc::clone(&state.store);
                                    let mid = message_id;
                                    let content_delta = assistant_msg
                                        .content
                                        .get(persisted_content_len..)
                                        .unwrap_or_default()
                                        .to_owned();
                                    let reasoning_delta = assistant_msg
                                        .reasoning
                                        .as_deref()
                                        .and_then(|r| r.get(persisted_reasoning_len..))
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_owned);
                                    match tokio::task::spawn_blocking(move || {
                                        store.append_message_content(
                                            mid,
                                            &content_delta,
                                            reasoning_delta.as_deref(),
                                        )?;
                                        Ok::<_, shale_store::StoreError>((
                                            content_delta,
                                            reasoning_delta,
                                        ))
                                    })
                                    .await
                                    {
                                        Ok(Ok((content_delta, reasoning_delta))) => {
                                            state.mark_stream_persisted(
                                                conversation_id,
                                                message_id,
                                                content_len,
                                                reasoning_len,
                                            );
                                            state.append_cached_message_content(
                                                conversation_id,
                                                message_id,
                                                &content_delta,
                                                reasoning_delta.as_deref(),
                                            );
                                        }
                                        Ok(Err(shale_store::StoreError::NotFound { .. }))
                                            if suppress_events.load(Ordering::SeqCst)
                                                || state
                                                    .is_conversation_deleted(conversation_id) => {}
                                        Ok(Err(err)) => {
                                            if !checkpoint_error_reported {
                                                checkpoint_error_reported = true;
                                                state.report_persistence_error(
                                                    "Failed to checkpoint streamed message",
                                                    err,
                                                );
                                            } else {
                                                tracing::error!(
                                                    error = %err,
                                                    message_id = %message_id,
                                                    "failed to checkpoint streamed message"
                                                );
                                            }
                                        }
                                        Err(err) => {
                                            if !checkpoint_error_reported {
                                                checkpoint_error_reported = true;
                                                state.report_persistence_error(
                                                    "Stream checkpoint persistence task failed",
                                                    err,
                                                );
                                            } else {
                                                tracing::error!(
                                                    error = %err,
                                                    message_id = %message_id,
                                                    "stream checkpoint persistence task failed"
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            last_persist = Instant::now();
                        }
                    }
                    Ok(CoalescedEvent::ToolCall {
                        provider_call_id,
                        name,
                        arguments,
                        provider_state,
                    }) => {
                        if let Some(ref ps) = provider_state {
                            replay_state.insert(provider_call_id.clone(), ps.clone());
                        }
                        pending_calls.push((provider_call_id, name, arguments, provider_state));
                    }
                    Ok(CoalescedEvent::Usage(u)) => {
                        round_usage = Some(u);
                    }
                    Ok(CoalescedEvent::Finished(summary)) => {
                        if let Some(u) = summary.usage {
                            round_usage = Some(u);
                        }
                        round_finish = Some(summary.finish_reason);
                    }
                    Err(ProviderError::Cancelled) => {
                        finalize_cancelled(
                            &state,
                            &mut assistant_msg,
                            combine_usage(total_usage, round_usage),
                            first_token_ms,
                            overall_started,
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                        return;
                    }
                    Err(err) => {
                        if cancel.is_cancelled() {
                            finalize_cancelled(
                                &state,
                                &mut assistant_msg,
                                combine_usage(total_usage, round_usage),
                                first_token_ms,
                                overall_started,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                        } else {
                            persist_and_emit_stream_error(
                                &state,
                                &mut assistant_msg,
                                err.to_string(),
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                        }
                        return;
                    }
                }
            }

            let round_content_end = assistant_msg.content.len();
            let round_index = u32::try_from(round).unwrap_or(u32::MAX);
            total_usage = combine_usage(total_usage, round_usage);

            if cancel.is_cancelled() {
                finalize_cancelled(
                    &state,
                    &mut assistant_msg,
                    total_usage,
                    first_token_ms,
                    overall_started,
                    &suppress_events,
                    &persist_lock,
                )
                .await;
                return;
            }

            // Length and content-filter stops must not run pending tool calls,
            // even when a prefix happens to be a valid JSON object.
            let blocked_reason = match round_finish {
                Some(FinishReason::Length) if !pending_calls.is_empty() => {
                    Some(TRUNCATED_TOOL_CALL_REASON)
                }
                Some(FinishReason::ContentFilter) if !pending_calls.is_empty() => {
                    Some(FILTERED_TOOL_CALL_REASON)
                }
                _ => None,
            };
            if let Some(reason) = blocked_reason {
                for (provider_call_id, wire_name, arguments, provider_state) in pending_calls {
                    let (server_id, tool_name) = match chat_req.resolve_tool(&wire_name) {
                        Some(tool_ref) => (tool_ref.server_id.clone(), tool_ref.tool_name.clone()),
                        None => ("unknown".to_owned(), wire_name),
                    };
                    let _refused = record_refused_tool_call(
                        &state,
                        &mut assistant_msg,
                        provider_call_id,
                        server_id,
                        tool_name,
                        arguments,
                        provider_state,
                        (round_index, round_content_start, round_content_end),
                        reason,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                }
                assistant_msg.usage = total_usage;
                let emitted = persist_and_emit_stream_error(
                    &state,
                    &mut assistant_msg,
                    reason.to_owned(),
                    &suppress_events,
                    &persist_lock,
                )
                .await;
                if emitted {
                    state.record_message_cost(&assistant_msg).await;
                }
                return;
            }

            // If no tool calls were requested, finish the turn normally.
            if pending_calls.is_empty() {
                if suppress_events.load(Ordering::SeqCst)
                    || state.is_conversation_deleted(conversation_id)
                {
                    return;
                }

                let total_ms = overall_started.elapsed().as_millis() as u64;
                let ttft_ms = first_token_ms.unwrap_or(total_ms);
                let out_tokens = total_usage.map_or(0, |u| u.output_tokens);
                let latency = ResponseLatency::from_metrics(ttft_ms, total_ms, out_tokens);

                assistant_msg.status = MessageStatus::Complete;
                assistant_msg.usage = total_usage;
                assistant_msg.latency = Some(latency);

                {
                    let _persist_guard = persist_lock.lock().await;
                    if suppress_events.load(Ordering::SeqCst)
                        || state.is_conversation_deleted(conversation_id)
                    {
                        return;
                    }
                    let store = Arc::clone(&state.store);
                    let snap = assistant_msg.clone();
                    match tokio::task::spawn_blocking(move || store.update_message(&snap)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(shale_store::StoreError::NotFound { .. }))
                            if suppress_events.load(Ordering::SeqCst)
                                || state.is_conversation_deleted(conversation_id) =>
                        {
                            return;
                        }
                        Ok(Err(err)) => {
                            state.report_persistence_error(
                                "Failed to persist completed message",
                                err,
                            );
                        }
                        Err(err) => {
                            state.report_persistence_error(
                                "Completed message persistence task failed",
                                err,
                            );
                        }
                    }
                }

                let emitted = state.finalize_stream_and_emit(
                    conversation_id,
                    message_id,
                    &suppress_events,
                    &assistant_msg,
                    CoreEvent::StreamFinished {
                        conversation_id,
                        message_id,
                        usage: total_usage,
                        latency: Some(latency),
                        status: MessageStatus::Complete,
                    },
                );
                if emitted {
                    state.record_message_cost(&assistant_msg).await;
                    state
                        .emit_conversation_summary_updated(conversation_id)
                        .await;
                    let user_turn_count = history.iter().filter(|m| m.role == Role::User).count();
                    if user_turn_count == 1
                        && let Some(first_user) = history.iter().find(|m| m.role == Role::User)
                    {
                        maybe_spawn_background_auto_title(
                            Arc::clone(&state),
                            conversation_id,
                            provider_id,
                            provider_kind,
                            model_id.clone(),
                            first_user.content.clone(),
                            assistant_msg.content.clone(),
                        );
                    }
                }
                return;
            }

            // Do not silently drop tool calls requested on the final allowed round
            // or mark the turn Complete: record each unexecuted call as Denied,
            // surface a stream error, and emit a warning notification.
            if round + 1 >= max_rounds {
                if suppress_events.load(Ordering::SeqCst)
                    || state.is_conversation_deleted(conversation_id)
                {
                    return;
                }

                let reason = format!("max tool rounds ({max_rounds}) reached");
                let skipped_count = pending_calls.len();
                for (provider_call_id, wire_name, arguments, provider_state) in pending_calls {
                    let (server_id, tool_name) = match chat_req.resolve_tool(&wire_name) {
                        Some(tool_ref) => (tool_ref.server_id.clone(), tool_ref.tool_name.clone()),
                        None => ("unknown".to_owned(), wire_name),
                    };
                    let _refused = record_refused_tool_call(
                        &state,
                        &mut assistant_msg,
                        provider_call_id,
                        server_id,
                        tool_name,
                        arguments,
                        provider_state,
                        (round_index, round_content_start, round_content_end),
                        &reason,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                }

                let total_ms = overall_started.elapsed().as_millis() as u64;
                let ttft_ms = first_token_ms.unwrap_or(total_ms);
                let out_tokens = total_usage.map_or(0, |u| u.output_tokens);
                let latency = ResponseLatency::from_metrics(ttft_ms, total_ms, out_tokens);

                assistant_msg.usage = total_usage;
                assistant_msg.latency = Some(latency);

                let error_msg = format!(
                    "Tool loop stopped: {reason}; {skipped_count} tool {} not executed.",
                    if skipped_count == 1 {
                        "call was"
                    } else {
                        "calls were"
                    }
                );
                let emitted = persist_and_emit_stream_error(
                    &state,
                    &mut assistant_msg,
                    error_msg.clone(),
                    &suppress_events,
                    &persist_lock,
                )
                .await;
                if emitted {
                    state.notify(
                        NotificationLevel::Warning,
                        "Tool Round Limit Reached",
                        error_msg,
                    );
                    state.record_message_cost(&assistant_msg).await;
                    state
                        .emit_conversation_summary_updated(conversation_id)
                        .await;
                }
                return;
            }

            // Execute requested MCP tool calls behind explicit Pending -> Approved/Denied gate.
            let mut round_records: Vec<ToolCallRecord> = Vec::with_capacity(pending_calls.len());
            for (provider_call_id, wire_name, arguments, provider_state) in pending_calls {
                if cancel.is_cancelled() {
                    break;
                }

                if !arguments.is_object() {
                    let (server_id, tool_name) = match chat_req.resolve_tool(&wire_name) {
                        Some(tool_ref) => (tool_ref.server_id.clone(), tool_ref.tool_name.clone()),
                        None => ("unknown".to_owned(), wire_name),
                    };
                    let refused = record_refused_tool_call(
                        &state,
                        &mut assistant_msg,
                        provider_call_id,
                        server_id,
                        tool_name,
                        arguments,
                        provider_state,
                        (round_index, round_content_start, round_content_end),
                        INVALID_TOOL_ARGUMENTS_REASON,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                    round_records.push(refused);
                    continue;
                }

                let Some(tool_ref) = chat_req.resolve_tool(&wire_name) else {
                    let mut failed =
                        ToolCallRecord::pending("unknown", wire_name.clone(), arguments);
                    failed.provider_call_id = Some(provider_call_id);
                    failed.provider_state = provider_state;
                    failed.round_index = Some(round_index);
                    failed.round_content_start = Some(round_content_start);
                    failed.round_content_end = Some(round_content_end);
                    failed.approval = ToolApprovalState::Denied {
                        reason: format!("unknown tool `{wire_name}`"),
                    };
                    failed.output = Some(ToolCallOutput {
                        content: format!("Error: unknown tool `{wire_name}`"),
                        is_error: true,
                        structured_content: None,
                    });
                    failed.finished_at = Some(Utc::now());
                    assistant_msg.tool_calls.push(failed.clone());
                    persist_tool_calls(
                        &state,
                        conversation_id,
                        message_id,
                        &assistant_msg.tool_calls,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                    round_records.push(failed.clone());
                    state.record_tool_call_and_emit(conversation_id, message_id, failed, false);
                    continue;
                };

                let mut record = ToolCallRecord::pending(
                    tool_ref.server_id.clone(),
                    tool_ref.tool_name.clone(),
                    arguments,
                );
                record.provider_call_id = Some(provider_call_id);
                record.provider_state = provider_state;
                record.round_index = Some(round_index);
                record.round_content_start = Some(round_content_start);
                record.round_content_end = Some(round_content_end);

                match state
                    .mcp
                    .request_approval_for_conversation(conversation_id, record.clone())
                {
                    Ok(tc_id) => {
                        let auto_approved = state
                            .mcp
                            .gate()
                            .get(tc_id)
                            .is_some_and(|r| r.approval == ToolApprovalState::Approved);
                        if auto_approved {
                            record.approval = ToolApprovalState::Approved;
                        }
                        let idx = assistant_msg.tool_calls.len();
                        assistant_msg.tool_calls.push(record.clone());
                        persist_tool_calls(
                            &state,
                            conversation_id,
                            message_id,
                            &assistant_msg.tool_calls,
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                        state.record_tool_call_and_emit(
                            conversation_id,
                            message_id,
                            record,
                            !auto_approved,
                        );

                        // Stop can land during the persist above. Checking
                        // before `select!` keeps an auto-approved call off the
                        // wire: an unbiased select may poll `await_and_execute`
                        // first and dispatch `tools/call` after Stop.
                        if cancel.is_cancelled() {
                            let _ = state.mcp.deny(tc_id, "generation stopped");
                            state.mcp.discard_unstarted(tc_id);
                            let stopped = generation_stopped_record(&assistant_msg.tool_calls[idx]);
                            assistant_msg.tool_calls[idx] = stopped.clone();
                            persist_tool_calls(
                                &state,
                                conversation_id,
                                message_id,
                                &assistant_msg.tool_calls,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                            state.record_tool_call_and_emit(
                                conversation_id,
                                message_id,
                                stopped.clone(),
                                false,
                            );
                            round_records.push(stopped);
                            break;
                        }

                        let completed = tokio::select! {
                            _ = cancel.cancelled() => {
                                // Dropping `await_and_execute` already ran. If
                                // `tools/call` was in flight, that drop notified
                                // the server and stashed a Cancelled record.
                                // Rewriting it as Denied would hide side effects.
                                if let Some(cancelled_rec) =
                                    state.mcp.take_cancelled_after_start(tc_id)
                                {
                                    cancelled_rec
                                } else {
                                    let _ = state.mcp.deny(tc_id, "generation stopped");
                                    generation_stopped_record(&assistant_msg.tool_calls[idx])
                                }
                            }
                            res = state.mcp.await_and_execute(tc_id, DEFAULT_CALL_TIMEOUT) => {
                                match res {
                                    Ok(finished) => finished,
                                    Err(err) => {
                                        let mut err_rec = assistant_msg.tool_calls[idx].clone();
                                        err_rec.output = Some(ToolCallOutput {
                                            content: format!("Tool execution failed: {err}"),
                                            is_error: true,
                                            structured_content: None,
                                        });
                                        err_rec.finished_at = Some(Utc::now());
                                        err_rec
                                    }
                                }
                            }
                        };

                        assistant_msg.tool_calls[idx] = completed.clone();
                        persist_tool_calls(
                            &state,
                            conversation_id,
                            message_id,
                            &assistant_msg.tool_calls,
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                        state.record_tool_call_and_emit(
                            conversation_id,
                            message_id,
                            completed.clone(),
                            false,
                        );
                        round_records.push(completed);
                        if cancel.is_cancelled() {
                            break;
                        }
                    }
                    Err(err) => {
                        record.approval = ToolApprovalState::Denied {
                            reason: err.to_string(),
                        };
                        record.output = Some(ToolCallOutput {
                            content: format!("Tool call rejected: {err}"),
                            is_error: true,
                            structured_content: None,
                        });
                        record.finished_at = Some(Utc::now());
                        assistant_msg.tool_calls.push(record.clone());
                        persist_tool_calls(
                            &state,
                            conversation_id,
                            message_id,
                            &assistant_msg.tool_calls,
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                        state.record_tool_call_and_emit(
                            conversation_id,
                            message_id,
                            record.clone(),
                            false,
                        );
                        round_records.push(record);
                        if cancel.is_cancelled() {
                            break;
                        }
                    }
                }
            }

            if cancel.is_cancelled() {
                finalize_cancelled(
                    &state,
                    &mut assistant_msg,
                    total_usage,
                    first_token_ms,
                    overall_started,
                    &suppress_events,
                    &persist_lock,
                )
                .await;
                return;
            }

            // Append this round's assistant + tool_call results into in-memory history
            // so the next provider round receives exact tool results + replay_state.
            // `round_msg.content` holds only this round's text (not the cumulative
            // `assistant_msg.content`), so clear cumulative content offsets while
            // preserving `provider_state`.
            for rec in &mut round_records {
                rec.round_index = None;
                rec.round_content_start = None;
                rec.round_content_end = None;
            }
            let mut round_msg = Message::assistant(
                conversation_id,
                assistant_msg.parent_id,
                provider_kind,
                model_id.clone(),
                round_text,
                MessageStatus::Complete,
            );
            if !round_reasoning.is_empty() {
                round_msg.reasoning = Some(round_reasoning);
            }
            round_msg.tool_calls = round_records;
            history.push(round_msg);
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn record_refused_tool_call(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    provider_call_id: String,
    server_id: String,
    tool_name: String,
    arguments: Value,
    provider_state: Option<Value>,
    round_span: (u32, usize, usize),
    reason: &str,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) -> ToolCallRecord {
    let mut record = ToolCallRecord::pending(server_id, tool_name, arguments);
    record.provider_call_id = Some(provider_call_id);
    record.provider_state = provider_state;
    record.round_index = Some(round_span.0);
    record.round_content_start = Some(round_span.1);
    record.round_content_end = Some(round_span.2);
    record.approval = ToolApprovalState::Denied {
        reason: reason.to_owned(),
    };
    record.output = Some(ToolCallOutput {
        content: reason.to_owned(),
        is_error: true,
        structured_content: None,
    });
    record.finished_at = Some(Utc::now());
    assistant_msg.tool_calls.push(record.clone());
    persist_tool_calls(
        state,
        assistant_msg.conversation_id,
        assistant_msg.id,
        &assistant_msg.tool_calls,
        suppress_events,
        persist_lock,
    )
    .await;
    state.record_tool_call_and_emit(
        assistant_msg.conversation_id,
        assistant_msg.id,
        record.clone(),
        false,
    );
    record
}

static TOOL_PERSIST_PAUSE: LazyLock<Mutex<HashSet<ConversationId>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn tool_persist_pause_armed(conversation_id: ConversationId) -> bool {
    TOOL_PERSIST_PAUSE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&conversation_id)
}

/// After a tool-call row is written, hold that persist for a short window.
///
/// Lets a test deliver Stop after the row is visible and before
/// `await_and_execute` is polled. Production never arms this.
pub fn pause_after_tool_persist(conversation_id: ConversationId) {
    TOOL_PERSIST_PAUSE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(conversation_id);
}

/// Clears [`pause_after_tool_persist`] for one conversation.
pub fn clear_pause_after_tool_persist(conversation_id: ConversationId) {
    TOOL_PERSIST_PAUSE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&conversation_id);
}

fn generation_stopped_record(record: &ToolCallRecord) -> ToolCallRecord {
    let mut stopped = record.clone();
    stopped.approval = ToolApprovalState::Denied {
        reason: "generation stopped".into(),
    };
    stopped.output = Some(ToolCallOutput {
        content: "Generation stopped by user.".into(),
        is_error: true,
        structured_content: None,
    });
    stopped.finished_at = Some(Utc::now());
    stopped
}

async fn persist_tool_calls(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    tool_calls: &[ToolCallRecord],
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) {
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        return;
    }
    let _persist_guard = persist_lock.lock().await;
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        return;
    }
    let store = Arc::clone(&state.store);
    let owned = tool_calls.to_vec();
    match tokio::task::spawn_blocking(move || store.update_message_tool_calls(message_id, &owned))
        .await
    {
        Ok(Ok(())) => {
            state.update_cached_message_tool_calls(conversation_id, message_id, tool_calls);
            if tool_persist_pause_armed(conversation_id) {
                // Tests Stop during this await, after the row is visible and
                // before the caller enters `select!`.
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
        }
        Ok(Err(shale_store::StoreError::NotFound { .. }))
            if suppress_events.load(Ordering::SeqCst)
                || state.is_conversation_deleted(conversation_id) => {}
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to persist tool call state", err);
        }
        Err(err) => {
            state.report_persistence_error("Tool call persistence task failed", err);
        }
    }
}

/// Resolves token usage for a cancelled stream turn.
///
/// Prefers provider-reported usage when output tokens were already reported;
/// otherwise estimates partial output (and reasoning) tokens from the text
/// received so far so session usage, cost summaries, and throughput remain
/// accurate after pressing Stop mid-stream.
fn resolve_cancelled_usage(
    provider_usage: Option<TokenUsage>,
    assistant_msg: &Message,
) -> Option<TokenUsage> {
    let est_content = shale_core::estimate_tokens(&assistant_msg.content) as u64;
    let est_reasoning = assistant_msg
        .reasoning
        .as_deref()
        .map_or(0, |r| shale_core::estimate_tokens(r) as u64);
    let est_output = est_content.saturating_add(est_reasoning);

    match provider_usage {
        Some(mut usage) => {
            if usage.output_tokens == 0 && est_output > 0 {
                usage.output_tokens = est_output;
                if usage.reasoning_tokens == 0 && est_reasoning > 0 {
                    usage.reasoning_tokens = est_reasoning;
                }
            }
            Some(usage)
        }
        None if est_output > 0 => Some(TokenUsage {
            input_tokens: 0,
            output_tokens: est_output,
            reasoning_tokens: est_reasoning,
            cached_tokens: 0,
            cache_creation_tokens: 0,
        }),
        None => None,
    }
}

async fn finalize_cancelled(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    usage: Option<TokenUsage>,
    first_token_ms: Option<u64>,
    started: Instant,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) {
    let conversation_id = assistant_msg.conversation_id;
    let message_id = assistant_msg.id;
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        return;
    }

    let resolved_usage = resolve_cancelled_usage(usage, assistant_msg);
    let out_tokens = resolved_usage.map_or(0, |u| u.output_tokens);
    let total_ms = started.elapsed().as_millis() as u64;
    let latency = if first_token_ms.is_some() || out_tokens > 0 {
        Some(ResponseLatency::from_metrics(
            first_token_ms.unwrap_or(total_ms),
            total_ms,
            out_tokens,
        ))
    } else {
        None
    };
    assistant_msg.status = MessageStatus::Cancelled;
    assistant_msg.usage = resolved_usage;
    assistant_msg.latency = latency;

    {
        let _persist_guard = persist_lock.lock().await;
        if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id)
        {
            return;
        }
        let store = Arc::clone(&state.store);
        let snap = assistant_msg.clone();
        match tokio::task::spawn_blocking(move || store.update_message(&snap)).await {
            Ok(Ok(())) => {}
            Ok(Err(shale_store::StoreError::NotFound { .. }))
                if suppress_events.load(Ordering::SeqCst)
                    || state.is_conversation_deleted(conversation_id) =>
            {
                return;
            }
            Ok(Err(err)) => {
                state.report_persistence_error("Failed to persist cancelled message", err);
            }
            Err(err) => {
                state.report_persistence_error("Cancelled message persistence task failed", err);
            }
        }
    }

    let emitted = state.finalize_stream_and_emit(
        conversation_id,
        message_id,
        suppress_events,
        assistant_msg,
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            usage: resolved_usage,
            latency,
            status: MessageStatus::Cancelled,
        },
    );
    if emitted {
        state.record_message_cost(assistant_msg).await;
        state
            .emit_conversation_summary_updated(conversation_id)
            .await;
    }
}

async fn persist_and_emit_stream_error(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    error: String,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) -> bool {
    let conversation_id = assistant_msg.conversation_id;
    let message_id = assistant_msg.id;
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        return false;
    }

    assistant_msg.status = MessageStatus::Error(error.clone());
    {
        let _persist_guard = persist_lock.lock().await;
        if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id)
        {
            return false;
        }
        let store = Arc::clone(&state.store);
        let snap = assistant_msg.clone();
        match tokio::task::spawn_blocking(move || store.update_message(&snap)).await {
            Ok(Ok(())) => {}
            Ok(Err(shale_store::StoreError::NotFound { .. }))
                if suppress_events.load(Ordering::SeqCst)
                    || state.is_conversation_deleted(conversation_id) =>
            {
                return false;
            }
            Ok(Err(err)) => {
                state.report_persistence_error("Failed to persist stream error state", err);
            }
            Err(err) => {
                state.report_persistence_error("Stream error persistence task failed", err);
            }
        }
    }

    state.finalize_stream_and_emit(
        conversation_id,
        message_id,
        suppress_events,
        assistant_msg,
        CoreEvent::StreamError {
            conversation_id,
            message_id,
            error,
        },
    )
}

fn combine_usage(a: Option<TokenUsage>, b: Option<TokenUsage>) -> Option<TokenUsage> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x + y),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

async fn handle_run_arena(state: &Arc<EngineState>, prompt: String, targets: Vec<ArenaTarget>) {
    if targets.is_empty() || targets.len() > MAX_ARENA_COLUMNS {
        state.notify(
            NotificationLevel::Warning,
            "Invalid Arena Request",
            format!("Arena requires between 1 and {MAX_ARENA_COLUMNS} model targets."),
        );
        return;
    }

    let columns: Vec<ArenaColumn> = targets
        .iter()
        .map(|t| ArenaColumn::new(t.provider_kind, t.model_id.clone(), t.params.clone()))
        .collect();

    let session = match ArenaSession::new(prompt.clone(), columns) {
        Ok(s) => s,
        Err(err) => {
            state.notify(NotificationLevel::Error, "Arena Error", err.to_string());
            return;
        }
    };

    let session_id = session.id;
    let cancel = state.shutdown.child_token();

    {
        let store = Arc::clone(&state.store);
        let sess_snap = session.clone();
        match tokio::task::spawn_blocking(move || store.save_arena_session(&sess_snap)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                state.report_persistence_error("Failed to persist initial Arena session", err);
            }
            Err(err) => {
                state.report_persistence_error("Arena session persistence task failed", err);
            }
        }
    }

    // Atomically cancel any previously streaming Arena run, register the new session,
    // and emit ArenaStarted before superseded columns can finish and emit ArenaColumnFinished.
    if let Ok(mut guard) = state.active_arenas.lock() {
        for run in guard.values() {
            run.cancel.cancel();
        }
        guard.insert(
            session_id,
            ArenaRun {
                session: session.clone(),
                cancel: cancel.clone(),
                remaining_columns: targets.len(),
                persist_lock: Arc::new(AsyncMutex::new(())),
            },
        );
        state.sync_active_arena_count(guard.len());
        state.emit(CoreEvent::ArenaStarted {
            session: Box::new(session),
        });
    }

    // Spawn up to 4 concurrent streaming column tasks, each with its own 8 ms coalescer.
    for (col_idx, target) in targets.into_iter().enumerate() {
        let s = Arc::clone(state);
        let col_cancel = cancel.child_token();
        let prompt_clone = prompt.clone();

        tokio::spawn(async move {
            run_arena_column(s, session_id, col_idx, prompt_clone, target, col_cancel).await;
        });
    }
}

async fn run_arena_column(
    state: Arc<EngineState>,
    session_id: ArenaSessionId,
    column_index: usize,
    prompt: String,
    target: ArenaTarget,
    cancel: CancellationToken,
) {
    let mut guard = ArenaColumnGuard {
        state: Arc::clone(&state),
        session_id,
        finished: false,
    };

    if cancel.is_cancelled() {
        finish_arena_column(
            &state,
            session_id,
            column_index,
            None,
            None,
            None,
            MessageStatus::Cancelled,
            &mut guard,
        )
        .await;
        return;
    }

    let (resolved_cfg, client) = match state
        .resolve_provider_client(target.provider_id, target.provider_kind)
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            let status = if cancel.is_cancelled() {
                MessageStatus::Cancelled
            } else {
                MessageStatus::Error(err)
            };
            finish_arena_column(
                &state,
                session_id,
                column_index,
                None,
                None,
                None,
                status,
                &mut guard,
            )
            .await;
            return;
        }
    };

    if cancel.is_cancelled() {
        finish_arena_column(
            &state,
            session_id,
            column_index,
            None,
            None,
            None,
            MessageStatus::Cancelled,
            &mut guard,
        )
        .await;
        return;
    }

    let synthetic_conv = ConversationId::new();
    let user_msg = Message::user(synthetic_conv, None, prompt);
    let req = ChatRequest::new(target.model_id.clone(), vec![user_msg], target.params)
        .with_discovered_max_output_tokens(state.cached_max_output_tokens(
            Some(resolved_cfg.id),
            target.provider_kind,
            &target.model_id,
        ));
    let started = Instant::now();

    let part_stream = match client.stream_chat(req, cancel.clone()).await {
        Ok(s) => s,
        Err(ProviderError::Cancelled) => {
            finish_arena_column(
                &state,
                session_id,
                column_index,
                None,
                None,
                None,
                MessageStatus::Cancelled,
                &mut guard,
            )
            .await;
            return;
        }
        Err(err) => {
            let status = if cancel.is_cancelled() {
                MessageStatus::Cancelled
            } else {
                MessageStatus::Error(err.to_string())
            };
            finish_arena_column(
                &state,
                session_id,
                column_index,
                None,
                None,
                None,
                status,
                &mut guard,
            )
            .await;
            return;
        }
    };

    let coalesce_cfg = CoalesceConfig::new(target.provider_kind, &target.model_id)
        .with_window(state.config.coalesce_window)
        .with_pricing(state.cached_pricing(
            Some(resolved_cfg.id),
            target.provider_kind,
            &target.model_id,
        ))
        .with_started_at(started);
    let mut stream = coalesce_stream(part_stream, coalesce_cfg);

    let mut final_usage = None;
    let mut final_latency = None;
    let mut final_cost = None;

    loop {
        let item = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            next_item = stream.next() => match next_item {
                Some(item) => item,
                None => break,
            },
        };
        match item {
            Ok(CoalescedEvent::Delta(delta)) => {
                if let Ok(mut arenas) = state.active_arenas.lock()
                    && let Some(run) = arenas.get_mut(&session_id)
                {
                    let _ = run.session.append_delta(
                        column_index,
                        &delta.text,
                        delta.reasoning.as_deref(),
                    );
                }
                state.emit(CoreEvent::ArenaDelta {
                    session_id,
                    column_index,
                    text_delta: delta.text,
                    reasoning_delta: delta.reasoning,
                });
            }
            Ok(CoalescedEvent::Usage(u)) => {
                final_usage = Some(u);
            }
            Ok(CoalescedEvent::Finished(summary)) => {
                if summary.usage.is_some() {
                    final_usage = summary.usage;
                }
                final_latency = Some(summary.latency);
                final_cost = summary.cost_usd;
            }
            Ok(CoalescedEvent::ToolCall { .. }) => {}
            Err(ProviderError::Cancelled) => {
                finish_arena_column(
                    &state,
                    session_id,
                    column_index,
                    final_usage,
                    final_latency,
                    final_cost,
                    MessageStatus::Cancelled,
                    &mut guard,
                )
                .await;
                return;
            }
            Err(err) => {
                let status = if cancel.is_cancelled() {
                    MessageStatus::Cancelled
                } else {
                    MessageStatus::Error(err.to_string())
                };
                finish_arena_column(
                    &state,
                    session_id,
                    column_index,
                    final_usage,
                    final_latency,
                    final_cost,
                    status,
                    &mut guard,
                )
                .await;
                return;
            }
        }
    }

    let status = if cancel.is_cancelled() {
        MessageStatus::Cancelled
    } else {
        MessageStatus::Complete
    };

    let latency = final_latency.unwrap_or_else(|| {
        let total_ms = started.elapsed().as_millis() as u64;
        ResponseLatency::from_metrics(
            total_ms,
            total_ms,
            final_usage.map_or(0, |u| u.output_tokens),
        )
    });

    finish_arena_column(
        &state,
        session_id,
        column_index,
        final_usage,
        Some(latency),
        final_cost,
        status,
        &mut guard,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn finish_arena_column(
    state: &Arc<EngineState>,
    session_id: ArenaSessionId,
    column_index: usize,
    usage: Option<TokenUsage>,
    latency: Option<ResponseLatency>,
    cost_usd: Option<f64>,
    status: MessageStatus,
    guard: &mut ArenaColumnGuard,
) {
    let persist_lock = state.active_arenas.lock().ok().and_then(|arenas| {
        arenas
            .get(&session_id)
            .map(|run| Arc::clone(&run.persist_lock))
    });
    let _persist_guard = match persist_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };

    let (snapshot, is_last_column) = {
        state
            .active_arenas
            .lock()
            .ok()
            .map_or((None, false), |mut arenas| {
                let mut should_remove = false;
                let snap = if let Some(run) = arenas.get_mut(&session_id) {
                    if let Some(col) = run.session.columns.get_mut(column_index) {
                        col.usage = usage;
                        col.latency = latency;
                        col.cost_usd = cost_usd;
                        col.status = status.clone();
                    }
                    run.remaining_columns = run.remaining_columns.saturating_sub(1);
                    let all_terminal = run.session.columns.iter().all(|c| {
                        !matches!(c.status, MessageStatus::Pending | MessageStatus::Streaming)
                    });
                    should_remove = run.remaining_columns == 0 || all_terminal;
                    Some(run.session.clone())
                } else {
                    None
                };
                if should_remove {
                    arenas.remove(&session_id);
                    if arenas.is_empty() && arenas.capacity() > MAX_IDLE_ARENA_CAPACITY {
                        arenas.shrink_to(MAX_IDLE_ARENA_CAPACITY);
                    }
                }
                state.sync_active_arena_count(arenas.len());
                (snap, should_remove)
            })
    };
    guard.finished = true;

    let mut saved_ok = false;
    let mut col_cost_meta = None;
    let mut session_has_usage = false;
    if let Some(sess) = snapshot {
        session_has_usage = sess.columns.iter().any(|c| c.usage.is_some());
        col_cost_meta = sess
            .columns
            .get(column_index)
            .map(|c| (c.provider_kind, c.model_id.clone()));
        let store = Arc::clone(&state.store);
        match tokio::task::spawn_blocking(move || store.save_arena_session(&sess)).await {
            Ok(Ok(())) => {
                saved_ok = true;
            }
            Ok(Err(err)) => {
                state.report_persistence_error("Failed to persist Arena session", err);
            }
            Err(err) => {
                state.report_persistence_error("Arena session persistence task failed", err);
            }
        }
    }
    drop(_persist_guard);

    state.emit(CoreEvent::ArenaColumnFinished {
        session_id,
        column_index,
        usage,
        latency,
        cost_usd,
        status,
    });

    if saved_ok {
        if let (Some(col_usage), Some((provider_kind, model_id))) = (usage, col_cost_meta) {
            state
                .record_incremental_cost(provider_kind, &model_id, col_usage, cost_usd)
                .await;
        } else if is_last_column && session_has_usage {
            state.emit_cost_summary().await;
        }
    }
}

async fn handle_pick_arena_winner(
    state: &Arc<EngineState>,
    session_id: ArenaSessionId,
    column_index: usize,
) {
    let updated = {
        state.active_arenas.lock().ok().and_then(|mut arenas| {
            let run = arenas.get_mut(&session_id)?;
            run.session.pick_winner(column_index).ok()?;
            Some(run.session.clone())
        })
    };

    let store = Arc::clone(&state.store);
    let res = tokio::task::spawn_blocking(move || {
        let mut session = match updated {
            Some(s) => s,
            None => {
                let mut loaded = store.load_arena_session(session_id)?;
                loaded.pick_winner(column_index)?;
                loaded
            }
        };
        if session.winner != Some(column_index) {
            session.pick_winner(column_index)?;
        }
        store.save_arena_session(&session)?;
        Ok::<_, shale_store::StoreError>(())
    })
    .await;

    match res {
        Ok(Ok(())) => {
            state.emit(CoreEvent::ArenaWinnerPicked {
                session_id,
                column_index,
            });
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Warning,
                "Arena Winner",
                format!("Could not record winner: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "pick_arena_winner panicked"),
    }
}

fn dispatch_cancel_quick_ask(state: &Arc<EngineState>, request_id: Option<u64>) {
    if let Ok(mut slot) = state.active_quick_ask.lock()
        && let Some(run) = slot.as_ref()
        && (request_id.is_none() || request_id == Some(run.request_id))
    {
        run.cancel.cancel();
        *slot = None;
    }
}

struct QuickAskStreamRequest {
    request_id: u64,
    prompt: String,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    params: ModelParams,
}

fn dispatch_run_quick_ask(
    state: &Arc<EngineState>,
    request_id: u64,
    prompt: String,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    params: ModelParams,
) {
    if prompt.trim().is_empty() {
        state.emit(CoreEvent::QuickAskCompleted {
            request_id,
            usage: None,
            latency: None,
            status: MessageStatus::Complete,
        });
        return;
    }

    let cancel = state.shutdown.child_token();
    if let Ok(mut slot) = state.active_quick_ask.lock() {
        let prev = slot.replace(QuickAskRun {
            request_id,
            cancel: cancel.clone(),
        });
        if let Some(prev) = prev {
            prev.cancel.cancel();
        }
    }

    let req = QuickAskStreamRequest {
        request_id,
        prompt,
        provider_id,
        provider,
        model_id,
        params,
    };
    let s = Arc::clone(state);
    tokio::spawn(async move {
        run_quick_ask_stream(s, req, cancel).await;
    });
}

fn resolve_active_preset_params(
    store: &Store,
) -> Result<Option<ModelParams>, shale_store::StoreError> {
    let params = store
        .get_setting(ACTIVE_PRESET_SETTING_KEY)?
        .and_then(|raw| raw.parse::<PresetId>().ok())
        .and_then(|pid| {
            store
                .list_presets()
                .ok()?
                .into_iter()
                .find(|p| p.id == pid)
                .map(|p| {
                    let mut params = p.default_params;
                    if params.system_prompt.is_none() && !p.system_prompt.trim().is_empty() {
                        params.system_prompt = Some(p.system_prompt);
                    }
                    params
                })
        });
    Ok(params)
}

async fn run_quick_ask_stream(
    state: Arc<EngineState>,
    req: QuickAskStreamRequest,
    cancel: CancellationToken,
) {
    let _guard = QuickAskGuard {
        state: Arc::clone(&state),
        request_id: req.request_id,
    };

    if cancel.is_cancelled() {
        state.emit(CoreEvent::QuickAskCompleted {
            request_id: req.request_id,
            usage: None,
            latency: None,
            status: MessageStatus::Cancelled,
        });
        return;
    }

    let (resolved_cfg, client) = match state
        .resolve_provider_client(req.provider_id, req.provider)
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            if cancel.is_cancelled() {
                state.emit(CoreEvent::QuickAskCompleted {
                    request_id: req.request_id,
                    usage: None,
                    latency: None,
                    status: MessageStatus::Cancelled,
                });
            } else {
                state.emit(CoreEvent::QuickAskError {
                    request_id: req.request_id,
                    error: err,
                });
            }
            return;
        }
    };

    if cancel.is_cancelled() {
        state.emit(CoreEvent::QuickAskCompleted {
            request_id: req.request_id,
            usage: None,
            latency: None,
            status: MessageStatus::Cancelled,
        });
        return;
    }

    let store = Arc::clone(&state.store);
    let resolved_params = tokio::task::spawn_blocking(move || resolve_active_preset_params(&store))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .unwrap_or(req.params);

    let synthetic_conv = ConversationId::new();
    let user_msg = Message::user(synthetic_conv, None, req.prompt);
    let chat_req = ChatRequest::new(req.model_id.clone(), vec![user_msg], resolved_params);
    let started = Instant::now();

    let part_stream = match client.stream_chat(chat_req, cancel.clone()).await {
        Ok(s) => s,
        Err(ProviderError::Cancelled) => {
            state.emit(CoreEvent::QuickAskCompleted {
                request_id: req.request_id,
                usage: None,
                latency: None,
                status: MessageStatus::Cancelled,
            });
            return;
        }
        Err(err) => {
            if cancel.is_cancelled() {
                state.emit(CoreEvent::QuickAskCompleted {
                    request_id: req.request_id,
                    usage: None,
                    latency: None,
                    status: MessageStatus::Cancelled,
                });
            } else {
                state.emit(CoreEvent::QuickAskError {
                    request_id: req.request_id,
                    error: err.to_string(),
                });
            }
            return;
        }
    };

    let coalesce_cfg = CoalesceConfig::new(req.provider, &req.model_id)
        .with_window(state.config.coalesce_window)
        .with_pricing(state.cached_pricing(Some(resolved_cfg.id), req.provider, &req.model_id))
        .with_started_at(started);
    let mut stream = coalesce_stream(part_stream, coalesce_cfg);

    let mut final_usage = None;
    let mut final_latency = None;

    loop {
        let item = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            next_item = stream.next() => match next_item {
                Some(item) => item,
                None => break,
            },
        };
        match item {
            Ok(CoalescedEvent::Delta(delta)) => {
                state.emit(CoreEvent::QuickAskDelta {
                    request_id: req.request_id,
                    text_delta: delta.text,
                    reasoning_delta: delta.reasoning,
                });
            }
            Ok(CoalescedEvent::Usage(u)) => {
                final_usage = Some(u);
            }
            Ok(CoalescedEvent::Finished(summary)) => {
                if summary.usage.is_some() {
                    final_usage = summary.usage;
                }
                final_latency = Some(summary.latency);
            }
            Ok(CoalescedEvent::ToolCall { .. }) => {}
            Err(ProviderError::Cancelled) => {
                state.emit(CoreEvent::QuickAskCompleted {
                    request_id: req.request_id,
                    usage: final_usage,
                    latency: final_latency,
                    status: MessageStatus::Cancelled,
                });
                return;
            }
            Err(err) => {
                if cancel.is_cancelled() {
                    state.emit(CoreEvent::QuickAskCompleted {
                        request_id: req.request_id,
                        usage: final_usage,
                        latency: final_latency,
                        status: MessageStatus::Cancelled,
                    });
                } else {
                    state.emit(CoreEvent::QuickAskError {
                        request_id: req.request_id,
                        error: err.to_string(),
                    });
                }
                return;
            }
        }
    }

    let status = if cancel.is_cancelled() {
        MessageStatus::Cancelled
    } else {
        MessageStatus::Complete
    };
    state.emit(CoreEvent::QuickAskCompleted {
        request_id: req.request_id,
        usage: final_usage,
        latency: final_latency,
        status,
    });
}

async fn handle_promote_quick_ask(
    state: &Arc<EngineState>,
    prompt: String,
    response: String,
    provider: ProviderKind,
    model_id: String,
    usage: Option<TokenUsage>,
    latency: Option<ResponseLatency>,
) {
    let store = Arc::clone(&state.store);
    let should_stream = response.trim().is_empty();
    let model_clone = model_id.clone();

    let res = tokio::task::spawn_blocking(move || {
        let title = derive_conversation_title(&prompt).unwrap_or_else(|| "Quick Ask".into());
        let conv = Conversation::new(title);
        let conv_id = conv.id;
        let mut tree = shale_core::ConversationTree::new(conv);
        let user_msg = Message::user(conv_id, None, prompt);
        let u_id = tree.insert_message(user_msg.clone())?;

        let stream_payload = if should_stream {
            let params = resolve_active_preset_params(&store)?.unwrap_or_default();
            let assistant_msg = Message::assistant(
                conv_id,
                Some(u_id),
                provider,
                model_clone,
                "",
                MessageStatus::Streaming,
            );
            tree.insert_message(assistant_msg.clone())?;
            Some((conv_id, assistant_msg, vec![user_msg], params))
        } else {
            let mut assistant_msg = Message::assistant(
                conv_id,
                Some(u_id),
                provider,
                model_clone,
                response,
                MessageStatus::Complete,
            );
            assistant_msg.usage = usage;
            assistant_msg.latency = latency;
            tree.insert_message(assistant_msg)?;
            None
        };

        store.save_tree(&tree)?;
        Ok::<_, shale_store::StoreError>((tree, stream_payload))
    })
    .await;

    match res {
        Ok(Ok((tree, stream_payload))) => {
            let promoted_id = tree.conversation().id;
            state.cache_tree(tree.clone());
            state.emit(CoreEvent::ConversationLoaded {
                tree: Box::new(tree),
            });
            state.emit_conversation_summary_updated(promoted_id).await;
            if let Some((conv_id, assistant_msg, history, params)) = stream_payload {
                spawn_assistant_stream(
                    Arc::clone(state),
                    conv_id,
                    assistant_msg,
                    history,
                    None,
                    provider,
                    model_id,
                    params,
                    false,
                );
            } else {
                state.notify(
                    NotificationLevel::Success,
                    "Promoted to Chat",
                    "Quick Ask exchange saved as a conversation.",
                );
            }
        }
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Promote Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "promote_quick_ask panicked"),
    }
}

async fn handle_refresh_models(
    state: &Arc<EngineState>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    cancel: BackgroundTaskCancel,
) {
    if cancel.is_cancelled() {
        return;
    }

    let gen_before = state
        .provider_cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .generation;

    let resolved = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        res = state.resolve_provider_client(provider_id, provider) => res,
    };

    match resolved {
        Ok((cfg, client)) => {
            let listed = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                res = client.list_models() => res,
            };
            if cancel.is_cancelled() {
                return;
            }
            match listed {
                Ok(models) => {
                    let provider_still_live = {
                        let cache = state
                            .provider_cache
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        cache.generation == gen_before
                            || cache
                                .configs
                                .as_ref()
                                .is_some_and(|cfgs| cfgs.iter().any(|c| c.id == cfg.id))
                    };
                    if provider_still_live
                        && let Ok(mut by_id) = state.model_catalog_by_provider.lock()
                    {
                        by_id.insert(cfg.id, models.clone());
                    }
                    if (provider_id.is_none() || cfg.kind != ProviderKind::OpenAiCompatible)
                        && let Ok(mut cat) = state.model_catalog.lock()
                    {
                        cat.insert(cfg.kind, models.clone());
                    }
                    state.emit(CoreEvent::ModelsUpdated {
                        provider_id: Some(cfg.id),
                        provider: cfg.kind,
                        models,
                    });
                }
                Err(err) => {
                    state.notify(
                        NotificationLevel::Warning,
                        format!("{} Model Refresh Failed", cfg.display_name),
                        err.to_string(),
                    );
                }
            }
        }
        Err(err) => {
            if !cancel.is_cancelled() {
                state.notify(
                    NotificationLevel::Warning,
                    format!("{} Configuration Error", provider.display_name()),
                    err,
                );
            }
        }
    }
}

async fn handle_export_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    format: ExportFormat,
    destination_path: String,
    cancel: BackgroundTaskCancel,
) {
    if cancel.is_cancelled() {
        return;
    }
    let cached = state.cached_tree_clone(conversation_id);
    let store = Arc::clone(&state.store);
    let state_for_overlay = Arc::clone(state);
    let export_dir_override = state.config.export_dir_override.clone();
    let cancel_flag = cancel.flag();
    let bridge_cancel = cancel.clone();
    let bridge = tokio::spawn(async move {
        bridge_cancel.cancelled().await;
    });
    let res = tokio::task::spawn_blocking(move || {
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        state_for_overlay.overlay_live_stream_onto_tree(conversation_id, &mut tree);
        let resolved = resolve_export_path(
            &destination_path,
            &tree.conversation().title,
            format,
            export_dir_override.as_deref(),
        )?;
        let payload = match format {
            ExportFormat::Markdown => export_conversation_markdown(&tree),
            ExportFormat::Json => export_conversation_json(&tree)?,
        };
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        write_private_file_atomic(&resolved, payload.as_bytes())?;
        Ok::<_, shale_store::StoreError>(Some(resolved))
    })
    .await;

    bridge.abort();

    if cancel.is_cancelled() {
        return;
    }
    match res {
        Ok(Ok(Some(resolved))) => {
            state.notify(
                NotificationLevel::Success,
                "Export Complete",
                format!("Exported conversation to {}", resolved.display()),
            );
        }
        Ok(Ok(None)) => {}
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Export Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "export task panicked"),
    }
}

fn default_export_dir(override_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = override_dir {
        return dir.to_path_buf();
    }
    dirs::download_dir()
        .or_else(dirs::document_dir)
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir)
}

fn sanitize_export_filename(title: &str, format: ExportFormat) -> String {
    let ext = match format {
        ExportFormat::Markdown => "md",
        ExportFormat::Json => "json",
    };
    let mut slug = String::with_capacity(64);
    let mut last_dash = false;
    for ch in title.trim().chars() {
        if slug.len() >= 60 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if (ch == '-' || ch == '_' || ch.is_whitespace()) && !slug.is_empty() && !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let stem = if trimmed.is_empty() {
        "conversation"
    } else {
        trimmed
    };
    format!("{stem}.{ext}")
}

fn resolve_export_path(
    raw_destination: &str,
    conversation_title: &str,
    format: ExportFormat,
    override_dir: Option<&Path>,
) -> shale_store::StoreResult<PathBuf> {
    if raw_destination.contains('\0') {
        return Err(shale_store::StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "export path must not contain NUL bytes",
        )));
    }
    let trimmed = raw_destination.trim();
    if trimmed.is_empty() {
        let dir = default_export_dir(override_dir);
        return Ok(dir.join(sanitize_export_filename(conversation_title, format)));
    }

    let raw = PathBuf::from(trimmed);
    if raw.is_absolute() {
        return Ok(raw);
    }

    // Resolve relative paths into a guaranteed-writable user directory (never a
    // potentially read-only packaged bundle CWD like `/`), rejecting `..` traversal.
    let mut safe_rel = PathBuf::new();
    for comp in raw.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => safe_rel.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(shale_store::StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "relative export path must not contain parent directory traversal (`..`)",
                )));
            }
        }
    }

    let base = default_export_dir(override_dir);
    if safe_rel.as_os_str().is_empty() {
        Ok(base.join(sanitize_export_filename(conversation_title, format)))
    } else {
        Ok(base.join(safe_rel))
    }
}

async fn handle_import_chatgpt(
    state: &Arc<EngineState>,
    source_path: String,
    cancel: BackgroundTaskCancel,
) {
    if cancel.is_cancelled() {
        return;
    }
    let store = Arc::clone(&state.store);
    let progress_state = Arc::clone(state);
    let path = PathBuf::from(&source_path);
    let cancel_flag = cancel.flag();
    let bridge_cancel = cancel.clone();
    let bridge = tokio::spawn(async move {
        bridge_cancel.cancelled().await;
    });
    let mut last_reported = 0u64;

    let res = tokio::task::spawn_blocking(move || {
        import_chatgpt_export_with_progress_cancellable(&store, &path, &cancel_flag, |report| {
            if report.imported_conversations >= last_reported + 25 {
                last_reported = report.imported_conversations;
                progress_state.emit(CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Importing ChatGPT Export".into(),
                    message: report.summary(),
                });
            }
        })
    })
    .await;

    bridge.abort();

    match res {
        Ok(Ok(report)) if report.cancelled => {
            tracing::info!(
                imported_conversations = report.imported_conversations,
                imported_messages = report.imported_messages,
                skipped_existing = report.skipped_existing,
                skipped_invalid = report.skipped_invalid,
                "ChatGPT import cancelled before completion"
            );
            state.notify(
                NotificationLevel::Warning,
                "ChatGPT Import Cancelled",
                format!(
                    "Import cancelled before completion (partially imported): {}",
                    report.summary()
                ),
            );
            if !state.shutdown.is_cancelled() {
                state.emit_conversations_loaded().await;
                state.emit_cost_summary().await;
            }
        }
        Ok(Ok(report)) => {
            state.clear_tree_cache();
            if !state.shutdown.is_cancelled() && !cancel.is_cancelled() {
                state.emit_conversations_loaded().await;
                state.emit_cost_summary().await;
            }
            state.notify(
                NotificationLevel::Success,
                "ChatGPT Import Complete",
                report.summary(),
            );
        }
        Ok(Err(err)) => {
            if !cancel.is_cancelled() {
                state.notify(
                    NotificationLevel::Error,
                    "ChatGPT Import Failed",
                    format!("{err}"),
                );
            }
        }
        Err(err) => tracing::error!(error = %err, "import_chatgpt task panicked"),
    }
}

async fn handle_import_auto(
    state: &Arc<EngineState>,
    source_path: String,
    cancel: BackgroundTaskCancel,
) {
    if cancel.is_cancelled() {
        return;
    }
    let store = Arc::clone(&state.store);
    let path = PathBuf::from(&source_path);
    let cancel_flag = cancel.flag();
    let bridge_cancel = cancel.clone();
    let bridge = tokio::spawn(async move {
        bridge_cancel.cancelled().await;
    });
    let res = tokio::task::spawn_blocking(move || {
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(shale_store::StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing to import symlink path: {}", path.display()),
                )));
            }
            Ok(_) => {}
            Err(err) => return Err(shale_store::StoreError::Io(err)),
        }
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        store
            .import_auto_path(&path, ImportOptions::default())
            .map(Some)
    })
    .await;

    bridge.abort();

    if cancel.is_cancelled() {
        return;
    }
    match res {
        Ok(Ok(Some(report))) => {
            state.clear_tree_cache();
            let summary_text = report.summary();
            let summary = ImportSummary {
                format: report.format.display_name().to_owned(),
                conversations_imported: report.conversations_imported,
                messages_imported: report.messages_imported,
                skipped: report.skipped,
                warnings: report.warnings,
            };
            state.emit_conversations_loaded().await;
            state.emit_cost_summary().await;
            state.emit(CoreEvent::ImportCompleted { summary });
            state.notify(NotificationLevel::Success, "Import Complete", summary_text);
        }
        Ok(Ok(None)) => {}
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Import Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "import_auto task panicked"),
    }
}

async fn handle_discover_local_runtimes(state: &Arc<EngineState>) {
    let discovered = match &state.config.local_discovery_targets {
        Some(targets) => {
            match discover_local_runtimes_at(targets, DEFAULT_LOCAL_DISCOVERY_TIMEOUT).await {
                Ok(list) => list,
                Err(err) => {
                    state.notify(
                        NotificationLevel::Warning,
                        "Local Runtime Discovery Failed",
                        err.to_string(),
                    );
                    state.emit(CoreEvent::LocalRuntimesDiscovered {
                        runtimes: Vec::new(),
                    });
                    return;
                }
            }
        }
        None => discover_local_runtimes(DEFAULT_LOCAL_DISCOVERY_TIMEOUT).await,
    };

    let summaries: Vec<DiscoveredRuntimeSummary> = discovered
        .into_iter()
        .map(|rt| DiscoveredRuntimeSummary {
            preset_id: rt.preset_id,
            display_name: rt.display_name,
            kind: rt.kind,
            base_url: rt.base_url,
            online: rt.online,
            models: rt.models,
            detected_server: rt.detected_server,
        })
        .collect();

    for rt in &summaries {
        if rt.online && !rt.models.is_empty() {
            if let Ok(mut cat) = state.model_catalog.lock() {
                cat.insert(rt.kind, rt.models.clone());
            }
            state.emit(CoreEvent::ModelsUpdated {
                provider_id: None,
                provider: rt.kind,
                models: rt.models.clone(),
            });
        }
    }

    let count = summaries.len();
    state.emit(CoreEvent::LocalRuntimesDiscovered {
        runtimes: summaries,
    });
    state.notify(
        NotificationLevel::Info,
        "Local Runtime Scan Complete",
        if count == 0 {
            "No local inference runtimes detected on localhost.".to_owned()
        } else {
            format!(
                "Detected {count} local inference runtime{}.",
                if count == 1 { "" } else { "s" }
            )
        },
    );
}

async fn handle_import_external_config(state: &Arc<EngineState>, source_path: String) {
    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    let path_hint = source_path.clone();

    let res = tokio::task::spawn_blocking(move || {
        let path = PathBuf::from(&source_path);
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(shale_store::StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to read symlink config: {}", path.display()),
            )));
        }
        if !meta.file_type().is_file() {
            return Err(shale_store::StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("external config path is not a regular file: {}", path.display()),
            )));
        }

        let file = std::fs::File::open(&path)?;
        let mut buf = Vec::new();
        let limit = (MAX_CONFIG_IMPORT_BYTES as u64).saturating_add(1);
        file.take(limit).read_to_end(&mut buf)?;
        if buf.len() > MAX_CONFIG_IMPORT_BYTES {
            return Err(shale_store::StoreError::Import(format!(
                "external config file exceeds maximum allowed size of {MAX_CONFIG_IMPORT_BYTES} bytes"
            )));
        }
        let json_str = String::from_utf8(buf).map_err(|_| {
            shale_store::StoreError::Import("external config file is not valid UTF-8".into())
        })?;

        let imported = detect_and_import_external_config(Some(&path_hint), &json_str)
            .map_err(|e| shale_store::StoreError::Import(e.to_string()))?;

        let source_app = imported.source.display_name().to_owned();
        let mut rehydrated_servers = Vec::with_capacity(imported.mcp_servers.len());

        for srv in imported.mcp_servers {
            let mut full_cfg = srv.to_mcp_server_config();
            // Merge extracted secret env/headers transiently ONLY to hand them to
            // `Store::upsert_mcp_server`, which writes all values exclusively into
            // `SecretStore` and strips every secret from SQLite `transport_json`.
            match &mut full_cfg.transport {
                McpTransport::Stdio { env, .. } => {
                    for (k, secret) in &srv.secret_env_vars {
                        env.insert(k.clone(), secret.expose().to_owned());
                    }
                }
                McpTransport::Http { headers, .. } => {
                    for (k, secret) in &srv.secret_headers {
                        headers.insert(k.clone(), secret.expose().to_owned());
                    }
                }
            }
            store.upsert_mcp_server(&full_cfg)?;
            let rehydrated = store.get_mcp_server(&full_cfg.id)?;
            rehydrated_servers.push(rehydrated);
        }

        let mut providers_imported = 0usize;
        if !imported.provider_models.is_empty() {
            let mut existing = store.list_provider_configs()?;
            for pm in imported.provider_models {
                let Some(mut pcfg) = pm.to_provider_config() else {
                    continue;
                };
                if let Some(ref api_key) = pm.api_key
                    && !api_key.is_empty()
                {
                    secrets.set(&pcfg.keychain_account, api_key)?;
                }
                if let Some(matched) = existing.iter().find(|c| {
                    c.kind == pcfg.kind
                        && c.base_url == pcfg.base_url
                        && c.keychain_account == pcfg.keychain_account
                }) {
                    pcfg.id = matched.id;
                } else {
                    existing.push(pcfg.clone());
                }
                store.upsert_provider_config(&pcfg)?;
                providers_imported += 1;
            }
        }

        Ok::<_, shale_store::StoreError>((source_app, rehydrated_servers, providers_imported))
    })
    .await;

    match res {
        Ok(Ok((source_app, rehydrated_servers, providers_imported))) => {
            let mcp_servers_imported = rehydrated_servers.len();
            for srv in rehydrated_servers {
                state.mcp.upsert_server(srv).await;
            }
            if mcp_servers_imported > 0 {
                state.emit_mcp_snapshot();
            }
            if providers_imported > 0 {
                state.invalidate_provider_cache();
                state.emit_providers_updated().await;
            }
            state.emit(CoreEvent::ExternalConfigImported {
                source_app: source_app.clone(),
                mcp_servers_imported,
                providers_imported,
            });
            state.notify(
                NotificationLevel::Success,
                format!("Imported {source_app} Config"),
                format!(
                    "Imported {mcp_servers_imported} MCP server{} and {providers_imported} provider{}.",
                    if mcp_servers_imported == 1 { "" } else { "s" },
                    if providers_imported == 1 { "" } else { "s" },
                ),
            );
        }
        Ok(Err(err)) => {
            state.invalidate_provider_cache();
            state.notify(
                NotificationLevel::Error,
                "External Config Import Failed",
                format!("{err}"),
            );
        }
        Err(err) => {
            state.invalidate_provider_cache();
            tracing::error!(error = %err, "import_external_config task panicked");
        }
    }
}

struct TokioEmbeddingAdapter {
    client: Arc<OpenAiEmbeddingClient>,
    handle: RuntimeHandle,
}

impl KnowledgeEmbedder for TokioEmbeddingAdapter {
    fn model_id(&self) -> &str {
        self.client.model_id()
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
        let owned: Vec<String> = texts.iter().map(|s| (*s).to_owned()).collect();
        let client = Arc::clone(&self.client);
        self.handle.block_on(async move {
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            client.embed(&refs).await.map_err(|e| e.to_string())
        })
    }
}

/// Normalizes an embedding or provider base URL for keychain matching by
/// trimming whitespace/trailing slashes and stripping an optional trailing
/// `/embeddings` path segment (case-insensitively).
fn normalize_embedding_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let suffix = "/embeddings";
    let base = if trimmed.len() >= suffix.len()
        && trimmed[trimmed.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
    {
        &trimmed[..trimmed.len() - suffix.len()]
    } else {
        trimmed
    };
    base.trim_end_matches('/').to_owned()
}

/// Resolves an optional [`OpenAiEmbeddingClient`] from persisted user
/// preferences (`ui.preferences.v1`). Returns `None` when semantic embeddings
/// are disabled, unconfigured, or invalid, triggering automatic lexical fallback.
async fn resolve_knowledge_embedder(
    state: &Arc<EngineState>,
) -> Option<Arc<OpenAiEmbeddingClient>> {
    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    let http_pool = Arc::clone(&state.http_client_pool);

    let resolved = tokio::task::spawn_blocking(move || {
        let Ok(Some(mut prefs)) = store.get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
        else {
            return None;
        };
        prefs.sanitize();
        if !prefs.knowledge_embeddings.is_configured() {
            return None;
        }

        let endpoint_norm = normalize_embedding_base_url(&prefs.knowledge_embeddings.endpoint_url);
        let api_key = store.list_provider_configs().ok().and_then(|configs| {
            configs.into_iter().find_map(|cfg| {
                let raw_base = if cfg.base_url.trim().is_empty() {
                    cfg.kind.default_base_url()
                } else {
                    cfg.base_url.as_str()
                };
                let cfg_base = normalize_embedding_base_url(raw_base);
                if cfg_base.is_empty() || !cfg_base.eq_ignore_ascii_case(&endpoint_norm) {
                    return None;
                }
                secrets.get(&cfg.keychain_account).ok().flatten()
            })
        });

        Some((
            prefs.knowledge_embeddings.endpoint_url,
            prefs.knowledge_embeddings.model,
            api_key,
        ))
    })
    .await;

    let (endpoint_url, model, api_key) = match resolved {
        Ok(Some(tuple)) => tuple,
        Ok(None) => return None,
        Err(err) => {
            tracing::error!(error = %err, "resolve_knowledge_embedder task panicked");
            return None;
        }
    };

    match OpenAiEmbeddingClient::new_with_pool(&endpoint_url, &model, api_key, &http_pool) {
        Ok(client) => Some(Arc::new(client)),
        Err(err) => {
            tracing::warn!(
                error = %err,
                model = %model,
                "invalid semantic embedding configuration; falling back to built-in lexical retrieval"
            );
            None
        }
    }
}

async fn handle_add_knowledge_folder(state: &Arc<EngineState>, path: String) {
    let embedder = resolve_knowledge_embedder(state)
        .await
        .map(|client| TokioEmbeddingAdapter {
            client,
            handle: RuntimeHandle::current(),
        });
    let store = Arc::clone(&state.store);
    let res = tokio::task::spawn_blocking(move || {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(shale_store::StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "knowledge folder path must not be empty",
            )));
        }
        let canonical = std::fs::canonicalize(trimmed)?;
        let canonical_str = canonical.to_string_lossy().into_owned();
        let folder = match store
            .list_knowledge_folders()?
            .into_iter()
            .find(|f| f.root_path == canonical_str)
        {
            Some(existing) => existing,
            None => store.add_knowledge_folder("", &canonical)?,
        };
        let embedder_ref: Option<&dyn KnowledgeEmbedder> =
            embedder.as_ref().map(|e| e as &dyn KnowledgeEmbedder);
        let stats = store.index_knowledge_folder_with_embedder(&folder.id, embedder_ref)?;
        Ok::<_, shale_store::StoreError>((folder, stats))
    })
    .await;

    match res {
        Ok(Ok((folder, stats))) => {
            state.emit(CoreEvent::KnowledgeFolderIndexed {
                folder_id: folder.id,
                files_indexed: stats.files_indexed,
                chunks_indexed: stats.chunks_written,
                elapsed_ms: stats.elapsed_ms,
            });
            state.emit_knowledge_folders_updated().await;
            state.notify(
                NotificationLevel::Success,
                "Knowledge Folder Indexed",
                format!(
                    "Indexed {} ({} files, {} chunks in {} ms).",
                    folder.name, stats.files_indexed, stats.chunks_written, stats.elapsed_ms
                ),
            );
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Knowledge Folder Error",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "add_knowledge_folder panicked"),
    }
}

async fn handle_remove_knowledge_folder(state: &Arc<EngineState>, folder_id: String) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.remove_knowledge_folder(&folder_id)).await {
        Ok(Ok(_)) => {
            state.emit_knowledge_folders_updated().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Knowledge Folder Error",
                format!("Could not remove folder: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "remove_knowledge_folder panicked"),
    }
}

async fn handle_toggle_knowledge_folder(
    state: &Arc<EngineState>,
    folder_id: String,
    enabled: bool,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.toggle_knowledge_folder(&folder_id, enabled))
        .await
    {
        Ok(Ok(())) => {
            state.emit_knowledge_folders_updated().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Knowledge Folder Error",
                format!("Could not update folder state: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "toggle_knowledge_folder panicked"),
    }
}

async fn handle_reindex_knowledge_folder(state: &Arc<EngineState>, folder_id: String) {
    let embedder = resolve_knowledge_embedder(state)
        .await
        .map(|client| TokioEmbeddingAdapter {
            client,
            handle: RuntimeHandle::current(),
        });
    let store = Arc::clone(&state.store);
    let fid = folder_id.clone();
    match tokio::task::spawn_blocking(move || {
        let embedder_ref: Option<&dyn KnowledgeEmbedder> =
            embedder.as_ref().map(|e| e as &dyn KnowledgeEmbedder);
        store.index_knowledge_folder_with_embedder(&fid, embedder_ref)
    })
    .await
    {
        Ok(Ok(stats)) => {
            state.emit(CoreEvent::KnowledgeFolderIndexed {
                folder_id,
                files_indexed: stats.files_indexed,
                chunks_indexed: stats.chunks_written,
                elapsed_ms: stats.elapsed_ms,
            });
            state.emit_knowledge_folders_updated().await;
        }
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Reindex Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "reindex_knowledge_folder panicked"),
    }
}

async fn handle_attach_files(state: &Arc<EngineState>, paths: Vec<String>) {
    for raw_path in paths {
        let trimmed = raw_path.trim().to_owned();
        if trimmed.is_empty() {
            continue;
        }
        let check_path = trimmed.clone();
        let is_dir =
            tokio::task::spawn_blocking(move || std::fs::metadata(&check_path).map(|m| m.is_dir()))
                .await;

        match is_dir {
            Ok(Ok(true)) => {
                handle_add_knowledge_folder(state, trimmed).await;
                continue;
            }
            Ok(Err(err)) => {
                let label = std::path::Path::new(&trimmed)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| trimmed.clone());
                let msg = format!("Could not read `{label}`: {err}");
                state.emit(CoreEvent::ContextAttachmentFailed {
                    label,
                    error: msg.clone(),
                    source_url: None,
                });
                state.notify(NotificationLevel::Warning, "Attachment Skipped", msg);
                continue;
            }
            Err(err) => {
                tracing::error!(error = %err, "attach_files metadata task panicked");
                continue;
            }
            Ok(Ok(false)) => {}
        }

        let ingest_path = trimmed.clone();
        match tokio::task::spawn_blocking(move || ingest_local_file(&ingest_path)).await {
            Ok(Ok(attachment)) => {
                state.emit(CoreEvent::ContextAttachmentReady {
                    attachment,
                    source_url: None,
                });
            }
            Ok(Err(err)) => {
                let label = std::path::Path::new(&trimmed)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| trimmed.clone());
                state.emit(CoreEvent::ContextAttachmentFailed {
                    label: label.clone(),
                    error: err.clone(),
                    source_url: None,
                });
                state.notify(
                    NotificationLevel::Warning,
                    "Attachment Skipped",
                    format!("{label}: {err}"),
                );
            }
            Err(err) => tracing::error!(error = %err, "attach_files ingestion task panicked"),
        }
    }
}

fn ingest_local_file(raw_path: &str) -> Result<Attachment, String> {
    use std::io::Read as _;

    let path = std::path::Path::new(raw_path);
    let meta = std::fs::metadata(path).map_err(|err| format!("unable to read file: {err}"))?;
    if !meta.is_file() {
        return Err("path is not a regular file".into());
    }

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "attachment".into());
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    let canonical_str = std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();

    // 1. Supported raster images (bounded by provider MAX_IMAGE_BYTES = 20 MiB)
    if let Some(image_mime) = image_mime_for_extension(&ext) {
        let max_bytes = shale_providers::MAX_IMAGE_BYTES as u64;
        if meta.len() > max_bytes {
            return Err(format!(
                "image exceeds the {} MiB vision limit",
                max_bytes / (1024 * 1024)
            ));
        }
        let file =
            std::fs::File::open(path).map_err(|err| format!("unable to open image: {err}"))?;
        let mut bytes =
            Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(1024 * 1024));
        file.take(max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| format!("unable to read image: {err}"))?;
        if bytes.len() as u64 > max_bytes {
            return Err(format!(
                "image exceeds the {} MiB vision limit",
                max_bytes / (1024 * 1024)
            ));
        }
        if bytes.is_empty() {
            return Err("image file is empty".into());
        }
        let size_bytes = bytes.len() as u64;
        let data_base64 = shale_core::encode_base64(&bytes);
        return Ok(Attachment {
            id: shale_core::AttachmentId::new(),
            name,
            mime_type: image_mime.to_owned(),
            kind: shale_core::AttachmentKind::Image,
            size_bytes,
            path: Some(canonical_str),
            data_base64: Some(data_base64),
        });
    }

    // 2. PDF documents via shale-store's pure-Rust text extractor
    if ext == "pdf" {
        let max_pdf = shale_store::MAX_INDEXABLE_FILE_BYTES;
        if meta.len() > max_pdf {
            return Err(format!(
                "PDF exceeds the {} MiB extraction limit",
                max_pdf / (1024 * 1024)
            ));
        }
        let file = std::fs::File::open(path).map_err(|err| format!("unable to open PDF: {err}"))?;
        let mut bytes =
            Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(512 * 1024));
        file.take(max_pdf + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| format!("unable to read PDF: {err}"))?;
        if bytes.len() as u64 > max_pdf {
            return Err(format!(
                "PDF exceeds the {} MiB extraction limit",
                max_pdf / (1024 * 1024)
            ));
        }
        let Some(mut extracted) = shale_store::extract_pdf_text(&bytes) else {
            return Err("PDF contains no extractable text".into());
        };
        if extracted.len() > shale_providers::MAX_INLINE_TEXT_BYTES {
            let mut end = shale_providers::MAX_INLINE_TEXT_BYTES;
            while end > 0 && !extracted.is_char_boundary(end) {
                end -= 1;
            }
            extracted.truncate(end);
            extracted.push_str("\n\n[Truncated at 512 KiB limit]");
        }
        let size_bytes = extracted.len() as u64;
        let data_base64 = shale_core::encode_base64(extracted.as_bytes());
        return Ok(Attachment {
            id: shale_core::AttachmentId::new(),
            name,
            mime_type: "text/plain".into(),
            kind: shale_core::AttachmentKind::File,
            size_bytes,
            path: Some(canonical_str),
            data_base64: Some(data_base64),
        });
    }

    // 3. Text, code, Markdown, JSON, YAML, TOML, SQL, etc. (bounded at 512 KiB)
    let max_text = shale_providers::MAX_INLINE_TEXT_BYTES;
    if meta.len() > (max_text as u64) * 4 {
        return Err(format!(
            "file exceeds the {} KiB inline context limit",
            max_text / 1024
        ));
    }

    let file = std::fs::File::open(path).map_err(|err| format!("unable to open file: {err}"))?;
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(max_text));
    file.take((max_text as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("unable to read file: {err}"))?;

    let truncated = bytes.len() > max_text;
    if truncated {
        bytes.truncate(max_text);
    }

    if bytes.contains(&0) {
        return Err("unsupported binary file (only text, code, Markdown, PDF, and PNG/JPEG/WebP/GIF images are supported)".into());
    }

    let mut text = if truncated {
        match std::str::from_utf8(&bytes) {
            Ok(s) => s.to_owned(),
            Err(err) if err.error_len().is_none() => bytes
                .get(..err.valid_up_to())
                .and_then(|valid| std::str::from_utf8(valid).ok())
                .map(str::to_owned)
                .ok_or_else(|| "unsupported non-UTF-8 binary file".to_owned())?,
            Err(_) => return Err("unsupported non-UTF-8 binary file".into()),
        }
    } else {
        String::from_utf8(bytes).map_err(|_| "unsupported non-UTF-8 binary file".to_owned())?
    };

    if truncated {
        text.push_str("\n\n[Truncated at 512 KiB limit]");
    }

    let size_bytes = text.len() as u64;
    let data_base64 = shale_core::encode_base64(text.as_bytes());
    Ok(Attachment {
        id: shale_core::AttachmentId::new(),
        name,
        mime_type: infer_text_mime_for_extension(&ext).to_owned(),
        kind: shale_core::AttachmentKind::File,
        size_bytes,
        path: Some(canonical_str),
        data_base64: Some(data_base64),
    })
}

fn image_mime_for_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

fn infer_text_mime_for_extension(ext: &str) -> &'static str {
    match ext {
        "md" | "markdown" => "text/markdown",
        "rs" => "text/x-rust",
        "py" => "text/x-python",
        "ts" | "tsx" => "text/typescript",
        "js" | "jsx" | "mjs" | "cjs" => "text/javascript",
        "json" => "application/json",
        "toml" => "application/toml",
        "yaml" | "yml" => "application/yaml",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "xml" => "application/xml",
        "sql" => "application/sql",
        "csv" => "text/csv",
        _ => "text/plain",
    }
}

async fn handle_fetch_url_context(state: &Arc<EngineState>, url: String) {
    match shale_providers::fetch_url_context(&url).await {
        Ok(fetched) => {
            let attachment = Attachment {
                id: shale_core::AttachmentId::new(),
                name: fetched.label,
                mime_type: "text/plain".into(),
                kind: shale_core::AttachmentKind::TextSnippet,
                size_bytes: fetched.size_bytes,
                path: Some(fetched.url),
                data_base64: Some(shale_core::encode_base64(fetched.content.as_bytes())),
            };
            state.emit(CoreEvent::ContextAttachmentReady {
                attachment,
                source_url: Some(url),
            });
        }
        Err(err) => {
            state.emit(CoreEvent::ContextAttachmentFailed {
                label: url.clone(),
                error: err.clone(),
                source_url: Some(url),
            });
            state.notify(NotificationLevel::Warning, "URL Context Error", err);
        }
    }
}

async fn handle_search_knowledge_preview(
    state: &Arc<EngineState>,
    query: String,
    folder_ids: Vec<String>,
    limit: usize,
) {
    let store = Arc::clone(&state.store);
    let q = query.clone();
    let capped = limit.clamp(1, 20);
    match tokio::task::spawn_blocking(move || {
        let filter = (!folder_ids.is_empty()).then_some(folder_ids.as_slice());
        let res = store.query_knowledge(filter, &q, capped)?;
        let folder_names: HashMap<String, String> = store
            .list_knowledge_folders()
            .unwrap_or_default()
            .into_iter()
            .map(|f| (f.id, f.name))
            .collect();
        Ok::<_, shale_store::StoreError>((res, folder_names))
    })
    .await
    {
        Ok(Ok((res, folder_names))) => {
            let hits = res
                .passages
                .into_iter()
                .map(|p| {
                    let folder_name = folder_names
                        .get(&p.folder_id)
                        .cloned()
                        .unwrap_or_else(|| "Knowledge".into());
                    shale_core::KnowledgePreviewHit {
                        folder_id: p.folder_id,
                        folder_name,
                        relative_path: p.relative_path,
                        start_line: p.start_line,
                        end_line: p.end_line,
                        excerpt: p.excerpt,
                        score: p.score,
                    }
                })
                .collect();
            state.emit(CoreEvent::KnowledgePreviewResults { query, hits });
        }
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "search_knowledge_preview failed");
            state.emit(CoreEvent::KnowledgePreviewResults {
                query,
                hits: Vec::new(),
            });
        }
        Err(err) => tracing::error!(error = %err, "search_knowledge_preview task panicked"),
    }
}

async fn handle_list_indexed_files(state: &Arc<EngineState>, query: String, limit: usize) {
    let store = Arc::clone(&state.store);
    let capped = limit.clamp(1, 200);
    match tokio::task::spawn_blocking(move || store.list_indexed_files(&query, capped)).await {
        Ok(Ok(files)) => {
            state.emit(CoreEvent::IndexedFilesLoaded { files });
        }
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "list_indexed_files failed");
        }
        Err(err) => tracing::error!(error = %err, "list_indexed_files task panicked"),
    }
}

async fn handle_check_for_updates(state: &Arc<EngineState>) {
    let checker_res = match &state.config.update_endpoint_override {
        Some(endpoint) => UpdateChecker::with_endpoint(endpoint),
        None => UpdateChecker::new(),
    };
    let checker = match checker_res {
        Ok(c) => c,
        Err(err) => {
            let message = err.to_string();
            state.emit(CoreEvent::UpdateCheckCompleted {
                status: UpdateCheckStatus::Error {
                    message: message.clone(),
                },
            });
            state.notify(NotificationLevel::Warning, "Update Check Failed", message);
            return;
        }
    };

    match checker.check_latest_release(APP_VERSION).await {
        Ok(UpdateStatus::UpToDate) => {
            state.emit(CoreEvent::UpdateCheckCompleted {
                status: UpdateCheckStatus::UpToDate {
                    current_version: APP_VERSION.to_owned(),
                },
            });
            state.notify(
                NotificationLevel::Success,
                "Up to Date",
                format!("Shale v{APP_VERSION} is the latest release."),
            );
        }
        Ok(UpdateStatus::UpdateAvailable(info)) => {
            let latest_version = info.version.to_string();
            state.emit(CoreEvent::UpdateCheckCompleted {
                status: UpdateCheckStatus::UpdateAvailable {
                    current_version: APP_VERSION.to_owned(),
                    latest_version: latest_version.clone(),
                    tag: info.tag,
                    release_url: info.release_url,
                    release_notes: info.release_notes,
                    asset_name: info.asset_name,
                    asset_url: info.asset_url,
                    expected_sha256: info.expected_sha256,
                },
            });
            state.notify(
                NotificationLevel::Info,
                "Update Available",
                format!("Shale v{latest_version} is available (installed: v{APP_VERSION})."),
            );
        }
        Err(err) => {
            let message = err.to_string();
            state.emit(CoreEvent::UpdateCheckCompleted {
                status: UpdateCheckStatus::Error {
                    message: message.clone(),
                },
            });
            state.notify(NotificationLevel::Warning, "Update Check Failed", message);
        }
    }
}

async fn handle_save_preferences(state: &Arc<EngineState>, mut preferences: AppPreferences) {
    preferences.sanitize();
    let store = Arc::clone(&state.store);
    let to_save = preferences.clone();
    match tokio::task::spawn_blocking(move || {
        store.set_setting_json(PREFERENCES_SETTING_KEY, &to_save)
    })
    .await
    {
        Ok(Ok(())) => {
            state.set_cached_preferences(&preferences);
            reconcile_mcp_always_allow_from_preferences(state, &preferences.always_allow_tools);
            state.emit(CoreEvent::PreferencesLoaded { preferences });
            state.reevaluate_monthly_spend_guardrail_from_cache();
        }
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to persist preferences", err);
        }
        Err(err) => tracing::error!(error = %err, "save_preferences panicked"),
    }
}

async fn handle_update_monthly_budget(
    state: &Arc<EngineState>,
    monthly_budget_usd: f64,
    warning_pct: Option<f64>,
    confirm_over_budget: Option<bool>,
) {
    let mut prefs = state.current_preferences();
    prefs.monthly_budget_usd = monthly_budget_usd;
    if let Some(pct) = warning_pct {
        prefs.budget_warning_pct = pct;
    }
    if let Some(confirm) = confirm_over_budget {
        prefs.confirm_over_budget_send = confirm;
    }
    handle_save_preferences(state, prefs).await;
}

fn reconcile_mcp_always_allow_from_preferences(state: &EngineState, desired_keys: &[String]) {
    let desired_set: HashSet<&str> = desired_keys.iter().map(String::as_str).collect();
    if let Ok(mut saved) = state.saved_always_allow.lock() {
        *saved = desired_keys.to_vec();
    }
    for active_key in state.mcp.always_allowed_canonical_keys() {
        if !desired_set.contains(active_key.as_str())
            && let Some((server_id, tool_name)) = parse_scoped_tool_key(&active_key)
        {
            state.mcp.revoke_always_allow(server_id, tool_name);
        }
    }
    for key in desired_keys {
        if let Some((server_id, tool_name)) = parse_scoped_tool_key(key) {
            let _ = state.mcp.set_always_allow(server_id, tool_name, true);
        }
    }
}

async fn prune_saved_always_allow_for_server(state: &Arc<EngineState>, server_id: &str) {
    let changed = state
        .saved_always_allow
        .lock()
        .map(|mut saved| {
            let before = saved.len();
            saved.retain(|key| parse_scoped_tool_key(key).is_some_and(|(sid, _)| sid != server_id));
            saved.len() != before
        })
        .unwrap_or(false);
    if !changed {
        return;
    }

    let store = Arc::clone(&state.store);
    let sid = server_id.to_owned();
    if let Ok(Ok(Some(prefs))) = tokio::task::spawn_blocking(move || {
        let Some(mut prefs) = store.get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)?
        else {
            return Ok::<_, shale_store::StoreError>(None);
        };
        let before = prefs.always_allow_tools.len();
        prefs
            .always_allow_tools
            .retain(|key| parse_scoped_tool_key(key).is_some_and(|(s, _)| s != sid));
        if prefs.always_allow_tools.len() != before {
            store.set_setting_json(PREFERENCES_SETTING_KEY, &prefs)?;
            Ok(Some(prefs))
        } else {
            Ok(None)
        }
    })
    .await
    {
        state.emit(CoreEvent::PreferencesLoaded { preferences: prefs });
    }
}

async fn handle_set_tool_always_allow(
    state: &Arc<EngineState>,
    server_id: String,
    tool_name: String,
    allowed: bool,
) {
    let canonical = scoped_tool_key(&server_id, &tool_name);
    if parse_scoped_tool_key(&canonical).is_none() {
        state.notify(
            NotificationLevel::Warning,
            "Invalid Tool Scope",
            "Always-allow permissions require a valid (server_id, tool_name) scope.",
        );
        return;
    }

    if let Err(err) = state.mcp.set_always_allow(&server_id, &tool_name, allowed) {
        state.notify(
            NotificationLevel::Warning,
            "Always-Allow Update Failed",
            format!("Could not update permission for `{server_id}/{tool_name}`: {err}"),
        );
        return;
    }

    let store = Arc::clone(&state.store);
    let key_clone = canonical.clone();
    match tokio::task::spawn_blocking(move || {
        let mut prefs = store
            .get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)?
            .unwrap_or_default();
        prefs.sanitize();
        if allowed {
            if !prefs.always_allow_tools.contains(&key_clone) {
                prefs.always_allow_tools.push(key_clone);
            }
        } else {
            prefs.always_allow_tools.retain(|k| k != &key_clone);
        }
        store.set_setting_json(PREFERENCES_SETTING_KEY, &prefs)?;
        Ok::<_, shale_store::StoreError>(prefs)
    })
    .await
    {
        Ok(Ok(prefs)) => {
            if let Ok(mut saved) = state.saved_always_allow.lock() {
                saved.clone_from(&prefs.always_allow_tools);
            }
            state.emit(CoreEvent::PreferencesLoaded { preferences: prefs });
        }
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to persist always-allow preference", err);
        }
        Err(err) => tracing::error!(error = %err, "set_tool_always_allow panicked"),
    }
}

async fn handle_create_folder(state: &Arc<EngineState>, name: String) {
    let trimmed = name.trim().to_owned();
    if trimmed.is_empty() {
        state.notify(
            NotificationLevel::Warning,
            "Invalid Folder Name",
            "Folder name cannot be empty.",
        );
        return;
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let existing = store.list_folders()?;
        let next_order = existing
            .iter()
            .map(|f| f.sort_order)
            .max()
            .map_or(0, |m| m.saturating_add(1));
        let folder = Folder {
            id: FolderId::new(),
            name: trimmed,
            sort_order: next_order,
        };
        store.create_folder(&folder)
    })
    .await
    {
        Ok(Ok(())) => {
            state.emit_conversations_loaded().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Folder Create Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "create_folder panicked"),
    }
}

async fn handle_rename_folder(state: &Arc<EngineState>, folder_id: FolderId, name: String) {
    let trimmed = name.trim().to_owned();
    if trimmed.is_empty() {
        state.notify(
            NotificationLevel::Warning,
            "Invalid Folder Name",
            "Folder name cannot be empty.",
        );
        return;
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.rename_folder(folder_id, &trimmed)).await {
        Ok(Ok(())) => {
            state.emit_conversations_loaded().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Folder Rename Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "rename_folder panicked"),
    }
}

async fn handle_delete_folder(state: &Arc<EngineState>, folder_id: FolderId) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.delete_folder(folder_id)).await {
        Ok(Ok(_)) => {
            state.clear_cached_folder(folder_id);
            state.emit_conversations_loaded().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Folder Delete Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "delete_folder panicked"),
    }
}

async fn handle_move_conversation_to_folder(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    folder_id: Option<FolderId>,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.move_conversation_to_folder(conversation_id, folder_id)?;
        store.get_conversation(conversation_id)
    })
    .await
    {
        Ok(Ok(conversation)) => {
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Move Conversation Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "move_conversation_to_folder panicked"),
    }
}

async fn handle_save_preset(state: &Arc<EngineState>, preset: AssistantPreset) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.upsert_preset(&preset)).await {
        Ok(Ok(())) => state.emit_presets_updated().await,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Preset Save Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "save preset panicked"),
    }
}

async fn handle_delete_preset(state: &Arc<EngineState>, preset_id: PresetId) {
    let store = Arc::clone(&state.store);
    let target_str = preset_id.to_string();
    match tokio::task::spawn_blocking(move || {
        let deleted = store.delete_preset(preset_id)?;
        if deleted
            && store.get_setting(ACTIVE_PRESET_SETTING_KEY)?.as_deref() == Some(target_str.as_str())
        {
            store.delete_setting(ACTIVE_PRESET_SETTING_KEY)?;
        }
        Ok::<_, shale_store::StoreError>(deleted)
    })
    .await
    {
        Ok(Ok(_)) => {
            state.clear_cached_preset(preset_id);
            state.emit_presets_updated().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Preset Delete Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "delete preset panicked"),
    }
}

async fn handle_save_prompt_template(state: &Arc<EngineState>, mut template: PromptTemplate) {
    let store = Arc::clone(&state.store);
    template.updated_at = Utc::now().timestamp_millis();
    match tokio::task::spawn_blocking(move || store.upsert_prompt_template(&template)).await {
        Ok(Ok(())) => state.emit_prompt_templates_updated().await,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Prompt Template Save Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "save prompt template panicked"),
    }
}

async fn handle_delete_prompt_template(state: &Arc<EngineState>, command: String) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.delete_prompt_template(&command)).await {
        Ok(Ok(_)) => state.emit_prompt_templates_updated().await,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Prompt Template Delete Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "delete prompt template panicked"),
    }
}

async fn handle_record_prompt_template_use(state: &Arc<EngineState>, command: String) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.record_prompt_template_use(&command)).await {
        Ok(Ok(true)) => state.emit_prompt_templates_updated().await,
        Ok(Ok(false)) => {}
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "failed to record prompt template usage");
        }
        Err(err) => tracing::error!(error = %err, "record prompt template use panicked"),
    }
}

async fn handle_import_prompt_templates(
    state: &Arc<EngineState>,
    json: String,
    mode: PromptImportMode,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let existing = store
            .list_prompt_templates()
            .map_err(|err| err.to_string())?;
        let mut library = PromptLibrary::from_templates(existing);
        let report = library
            .import_json(&json, mode)
            .map_err(|err| err.to_string())?;
        store
            .replace_all_prompt_templates(library.all())
            .map_err(|err| err.to_string())?;
        Ok::<_, String>(report)
    })
    .await
    {
        Ok(Ok(report)) => {
            state.emit_prompt_templates_updated().await;
            state.notify(
                NotificationLevel::Success,
                "Prompt Library Imported",
                format!(
                    "Added {}, updated {}, skipped {} templates.",
                    report.added, report.updated, report.skipped
                ),
            );
        }
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Prompt Import Failed", err);
        }
        Err(err) => tracing::error!(error = %err, "import prompt templates panicked"),
    }
}

async fn handle_delete_provider_config(state: &Arc<EngineState>, provider_id: ProviderId) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.delete_provider_config(provider_id)).await {
        Ok(Ok(_)) => {
            if let Ok(mut by_id) = state.model_catalog_by_provider.lock() {
                by_id.remove(&provider_id);
            }
            state.invalidate_provider_cache();
            state.emit_providers_updated().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Provider Delete Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "delete provider config panicked"),
    }
}

async fn handle_install_provider_preset(state: &Arc<EngineState>, preset_id: String) {
    let Some(preset) = find_provider_preset(&preset_id) else {
        state.notify(
            NotificationLevel::Warning,
            "Unknown Provider Preset",
            format!("No built-in provider preset found for `{preset_id}`."),
        );
        return;
    };

    let mut cfg = preset.to_provider_config();
    let preset_models = preset.default_models.clone();
    let display_name = preset.display_name.clone();
    let store = Arc::clone(&state.store);

    match tokio::task::spawn_blocking(move || {
        let existing = store.list_provider_configs()?;
        if let Some(matched) = existing
            .iter()
            .find(|c| c.kind == cfg.kind && c.keychain_account == cfg.keychain_account)
        {
            cfg.id = matched.id;
        }
        store.upsert_provider_config(&cfg)?;
        Ok::<_, shale_store::StoreError>(cfg)
    })
    .await
    {
        Ok(Ok(saved_cfg)) => {
            if !preset_models.is_empty() {
                if let Ok(mut by_id) = state.model_catalog_by_provider.lock() {
                    by_id.insert(saved_cfg.id, preset_models.clone());
                }
                state.emit(CoreEvent::ModelsUpdated {
                    provider_id: Some(saved_cfg.id),
                    provider: saved_cfg.kind,
                    models: preset_models,
                });
            }
            state.invalidate_provider_cache();
            state.emit_providers_updated().await;
            state.notify(
                NotificationLevel::Success,
                "Provider Preset Installed",
                format!("Installed {display_name} ({}).", saved_cfg.base_url),
            );
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Provider Preset Install Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "install_provider_preset panicked"),
    }
}

async fn handle_save_mcp_server(state: &Arc<EngineState>, config: McpServerConfig) {
    let store = Arc::clone(&state.store);
    let server_id = config.id.clone();
    let cfg_for_store = config;
    match tokio::task::spawn_blocking(move || {
        store.upsert_mcp_server(&cfg_for_store)?;
        store.get_mcp_server(&cfg_for_store.id)
    })
    .await
    {
        Ok(Ok(rehydrated)) => {
            let should_connect = rehydrated.enabled;
            state.mcp.upsert_server(rehydrated).await;
            prune_saved_always_allow_for_server(state, &server_id).await;
            state.emit_mcp_snapshot();

            if should_connect {
                let s = Arc::clone(state);
                tokio::spawn(async move {
                    if let Err(err) = s.mcp.connect(&server_id).await {
                        s.notify(
                            NotificationLevel::Warning,
                            "MCP Connection Failed",
                            format!("Server `{server_id}` failed to connect: {err}"),
                        );
                    }
                    s.emit_mcp_snapshot();
                });
            }
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "MCP Save Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "save mcp server panicked"),
    }
}

async fn handle_set_mcp_server_enabled(state: &Arc<EngineState>, server_id: String, enabled: bool) {
    let store = Arc::clone(&state.store);
    let sid = server_id.clone();
    match tokio::task::spawn_blocking(move || store.set_mcp_server_enabled(&sid, enabled)).await {
        Ok(Ok(rehydrated)) => {
            if state.mcp.set_enabled(&server_id, enabled).await.is_err() {
                state.mcp.upsert_server(rehydrated).await;
            }
            state.emit_mcp_snapshot();

            if enabled {
                let s = Arc::clone(state);
                tokio::spawn(async move {
                    if let Err(err) = s.mcp.connect(&server_id).await {
                        s.notify(
                            NotificationLevel::Warning,
                            "MCP Connection Failed",
                            format!("Server `{server_id}` failed to connect: {err}"),
                        );
                    } else {
                        s.sync_saved_always_allow_to_mcp();
                    }
                    s.emit_mcp_snapshot();
                });
            }
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "MCP Toggle Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "set_mcp_server_enabled panicked"),
    }
}

async fn handle_import_zed_theme(state: &Arc<EngineState>, json: String) {
    match import_zed_theme_json(&json) {
        Ok(themes) => {
            let count = themes.len();
            let store = Arc::clone(&state.store);
            let to_save = themes.clone();
            match tokio::task::spawn_blocking(move || {
                let mut existing: BTreeMap<String, shale_core::ShaleThemeTokens> = store
                    .get_setting_json::<Vec<shale_core::ShaleThemeTokens>>(
                        IMPORTED_THEMES_SETTING_KEY,
                    )?
                    .unwrap_or_default()
                    .into_iter()
                    .map(|t| (t.name.clone(), t))
                    .collect();
                for t in to_save {
                    existing.insert(t.name.clone(), t);
                }
                let merged: Vec<_> = existing.into_values().collect();
                store.set_setting_json(IMPORTED_THEMES_SETTING_KEY, &merged)
            })
            .await
            {
                Ok(Ok(())) => {
                    state.emit(CoreEvent::ThemesImported { themes });
                    state.notify(
                        NotificationLevel::Success,
                        "Theme Imported",
                        format!("Imported {count} Zed theme(s)."),
                    );
                }
                Ok(Err(err)) => {
                    tracing::error!(error = %err, "failed to persist imported Zed themes");
                    state.notify(
                        NotificationLevel::Error,
                        "Theme Import Failed",
                        format!("Could not persist imported theme(s): {err}"),
                    );
                }
                Err(err) => {
                    tracing::error!(error = %err, "import_zed_theme persistence task panicked");
                    state.notify(
                        NotificationLevel::Error,
                        "Theme Import Failed",
                        format!("Theme persistence task failed: {err}"),
                    );
                }
            }
        }
        Err(err) => {
            state.notify(
                NotificationLevel::Error,
                "Theme Import Failed",
                format!("{err}"),
            );
        }
    }
}

fn derive_conversation_title(content: &str) -> Option<String> {
    let mut in_fence = false;
    let mut first_line = None;
    for raw in content.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() {
            continue;
        }
        first_line = Some(trimmed);
        break;
    }
    let first_line = first_line?;
    let mut cleaned = first_line
        .trim_start_matches('#')
        .trim_start_matches('>')
        .trim_start()
        .trim_start_matches("- ")
        .trim_start_matches("* ")
        .trim_start_matches("+ ")
        .trim()
        .replace('`', "");
    cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = cleaned
        .trim_matches(['"', '\'', '*', '_'])
        .trim_end_matches(['.', '?', '!', ':', ';'])
        .trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut chars = trimmed.chars();
    let head: String = chars.by_ref().take(60).collect();
    if chars.next().is_some() {
        Some(format!("{}...", head.trim_end()))
    } else {
        Some(head)
    }
}

/// Resolves a fast/cheap utility model ID when `AutoTitleMode::FastModel` is active.
fn resolve_fast_utility_model(provider: ProviderKind, fallback_model_id: &str) -> String {
    match provider {
        ProviderKind::Anthropic => "claude-haiku-4-5-20251001".to_owned(),
        ProviderKind::OpenAi => "gpt-4.1-mini".to_owned(),
        ProviderKind::Google => "gemini-2.5-flash".to_owned(),
        ProviderKind::OpenRouter
        | ProviderKind::Ollama
        | ProviderKind::LmStudio
        | ProviderKind::OpenAiCompatible => fallback_model_id.to_owned(),
    }
}

/// Sanitizes an LLM-returned conversation title: takes the first non-empty line,
/// strips surrounding quotes/markdown formatting, and caps length at 60 chars.
fn sanitize_llm_title(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let stripped = line
        .trim_start_matches('#')
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '*' | '_' | ':'))
        .trim();
    if stripped.is_empty() {
        return None;
    }
    let mut out = String::new();
    for ch in stripped.chars().take(60) {
        out.push(ch);
    }
    let cleaned = out.trim().to_owned();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Runs a lightweight non-streaming text collection against a resolved provider client
/// (used for background auto-titling and branch compaction).
async fn collect_provider_completion(
    state: &Arc<EngineState>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: &str,
    prompt: String,
    params: ModelParams,
    timeout: Duration,
) -> Option<String> {
    let (_cfg, client) = state
        .resolve_provider_client(provider_id, provider)
        .await
        .ok()?;
    let cancel = state.shutdown.child_token();
    let synthetic_conv = ConversationId::new();
    let user_msg = Message::user(synthetic_conv, None, prompt);
    let chat_req = ChatRequest::new(model_id.to_owned(), vec![user_msg], params);

    let fut = async {
        let mut part_stream = client.stream_chat(chat_req, cancel.clone()).await.ok()?;
        let mut collected = String::new();
        while let Some(item) = part_stream.next().await {
            if cancel.is_cancelled() {
                return None;
            }
            if let Ok(shale_providers::StreamPart::Text(delta)) = item {
                collected.push_str(&delta);
            }
        }
        Some(collected)
    };

    tokio::time::timeout(timeout, fut).await.ok().flatten()
}

/// Spawns a fire-and-forget background task to refine a new conversation's title
/// after its first completed assistant turn. Never blocks streaming and never
/// overwrites titles manually set via [`AppCommand::RenameConversation`].
fn maybe_spawn_background_auto_title(
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    first_user_content: String,
    first_assistant_content: String,
) {
    let mode = state.current_preferences().auto_title_mode;
    if mode == AutoTitleMode::Off || state.is_manually_renamed(conversation_id) {
        return;
    }

    // Prompts that are already trivially concise (<= 3 words and <= 32 chars) do not
    // need an extra background LLM round-trip on top of the cleaned heuristic title.
    let trimmed_prompt = first_user_content.trim();
    if trimmed_prompt.split_whitespace().count() <= 3 && trimmed_prompt.chars().count() <= 32 {
        return;
    }

    // Only refine conversations whose current title is still default or matches the
    // immediate heuristic title; never overwrite pre-named or forked conversations.
    if let Some(tree) = state.cached_tree_clone(conversation_id) {
        let current = tree.conversation().title.trim();
        let heuristic = derive_conversation_title(&first_user_content);
        let core_auto_title = shale_core::generate_auto_title(&first_user_content);
        let is_auto_eligible = current.is_empty()
            || current.eq_ignore_ascii_case("new chat")
            || current.eq_ignore_ascii_case(FALLBACK_CONVERSATION_TITLE)
            || heuristic.as_deref() == Some(current)
            || current == core_auto_title;
        if !is_auto_eligible {
            return;
        }
    }

    let target_model = match mode {
        AutoTitleMode::Off => return,
        AutoTitleMode::ActiveModel => model_id,
        AutoTitleMode::FastModel => resolve_fast_utility_model(provider, &model_id),
    };

    tokio::spawn(async move {
        // Brief non-blocking settle delay so the UI finishes rendering StreamFinished
        // and any immediate rename/delete/shutdown cancels before issuing an HTTP call.
        tokio::select! {
            _ = state.shutdown.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(120)) => {}
        }
        if state.shutdown.is_cancelled()
            || state.is_conversation_deleted(conversation_id)
            || state.is_manually_renamed(conversation_id)
        {
            return;
        }

        // Consult SQLite's durable manual-title flag before issuing an LLM
        // request so manual renames evicted from the bounded in-memory set (or
        // saved before a restart) are respected without wasting a network call.
        let store_check = Arc::clone(&state.store);
        match tokio::task::spawn_blocking(move || {
            store_check.is_conversation_title_manually_set(conversation_id)
        })
        .await
        {
            Ok(Ok(true)) => {
                state.mark_manually_renamed(conversation_id);
                return;
            }
            Ok(Ok(false)) => {}
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "background auto-title manual flag check failed");
                return;
            }
            Err(err) => {
                tracing::debug!(error = %err, "background auto-title manual flag check panicked");
                return;
            }
        }

        let user_snippet: String = first_user_content.chars().take(600).collect();
        let assistant_snippet: String = first_assistant_content.chars().take(400).collect();
        let prompt = format!(
            "Generate a concise 3 to 6 word title for this conversation. \
             Return ONLY the plain title with no quotes, markdown, or trailing punctuation.\n\n\
             User: {user_snippet}\n\nAssistant: {assistant_snippet}"
        );
        let params = ModelParams {
            temperature: Some(0.2),
            max_tokens: Some(24),
            ..ModelParams::default()
        };

        let Some(raw) = collect_provider_completion(
            &state,
            provider_id,
            provider,
            &target_model,
            prompt,
            params,
            Duration::from_secs(12),
        )
        .await
        else {
            return;
        };

        let Some(refined_title) = sanitize_llm_title(&raw) else {
            return;
        };

        if state.shutdown.is_cancelled()
            || state.is_conversation_deleted(conversation_id)
            || state.is_manually_renamed(conversation_id)
        {
            return;
        }

        let store = Arc::clone(&state.store);
        let title_for_db = refined_title.clone();
        match tokio::task::spawn_blocking(move || {
            if !store.auto_rename_conversation_if_not_manual(conversation_id, &title_for_db)? {
                return Ok(None);
            }
            store.get_conversation(conversation_id).map(Some)
        })
        .await
        {
            Ok(Ok(Some(conversation))) => {
                if !state.is_manually_renamed(conversation_id)
                    && !state.is_conversation_deleted(conversation_id)
                {
                    state.update_cached_conversation(&conversation);
                    state.emit(CoreEvent::ConversationUpdated { conversation });
                    state
                        .emit_conversation_summary_updated(conversation_id)
                        .await;
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "background auto-title persistence skipped");
            }
            Err(err) => {
                tracing::debug!(error = %err, "background auto-title blocking task failed");
            }
        }
    });
}

async fn handle_regenerate_title(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
) {
    state.flush_dirty_active_streams().await;
    let cached = state.cached_tree_clone(conversation_id);
    let store = Arc::clone(&state.store);

    let extracted = match tokio::task::spawn_blocking(move || {
        let tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        let path: Vec<&Message> = tree
            .conversation()
            .active_leaf
            .map(|leaf| tree.active_path(leaf))
            .unwrap_or_default();
        let first_user = path
            .iter()
            .find(|m| m.role == Role::User)
            .map(|m| m.content.clone())
            .or_else(|| {
                tree.all_messages()
                    .find(|m| m.role == Role::User)
                    .map(|m| m.content.clone())
            });
        let first_assistant = path
            .iter()
            .find(|m| m.role == Role::Assistant && !m.content.trim().is_empty())
            .map(|m| m.content.clone());
        Ok::<_, shale_store::StoreError>((first_user, first_assistant))
    })
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Regenerate Title Failed",
                format!("{err}"),
            );
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "regenerate title load panicked");
            return;
        }
    };

    let Some(first_user) = extracted.0 else {
        state.notify(
            NotificationLevel::Info,
            "Nothing to Title",
            "Send a message first before regenerating the conversation title.",
        );
        return;
    };

    let mode = state.current_preferences().auto_title_mode;
    let target_model = match mode {
        AutoTitleMode::FastModel => resolve_fast_utility_model(provider, &model_id),
        AutoTitleMode::Off | AutoTitleMode::ActiveModel => model_id,
    };

    let user_snippet: String = first_user.chars().take(600).collect();
    let assistant_snippet: String = extracted
        .1
        .as_deref()
        .unwrap_or("")
        .chars()
        .take(400)
        .collect();
    let prompt = format!(
        "Generate a concise 3 to 6 word title for this conversation. \
         Return ONLY the plain title with no quotes, markdown, or trailing punctuation.\n\n\
         User: {user_snippet}\n\nAssistant: {assistant_snippet}"
    );
    let params = ModelParams {
        temperature: Some(0.2),
        max_tokens: Some(24),
        ..ModelParams::default()
    };

    let new_title = collect_provider_completion(
        state,
        provider_id,
        provider,
        &target_model,
        prompt,
        params,
        Duration::from_secs(12),
    )
    .await
    .and_then(|raw| sanitize_llm_title(&raw))
    .or_else(|| derive_conversation_title(&first_user))
    .unwrap_or_else(|| FALLBACK_CONVERSATION_TITLE.to_owned());

    let store = Arc::clone(&state.store);
    let title_for_db = new_title.clone();
    match tokio::task::spawn_blocking(move || {
        store.rename_conversation(conversation_id, &title_for_db)?;
        store.get_conversation(conversation_id)
    })
    .await
    {
        Ok(Ok(conversation)) => {
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
            state.notify(
                NotificationLevel::Success,
                "Title Updated",
                format!("Renamed conversation to \"{new_title}\"."),
            );
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Regenerate Title Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "regenerate title persist panicked"),
    }
}

/// Deterministic offline fallback summary when a provider is unreachable during branch compaction.
fn build_offline_compaction_summary(path: &[Message]) -> String {
    let mut decisions = Vec::new();
    let mut tasks = Vec::new();
    let mut references = Vec::new();

    for msg in path {
        let trimmed = msg.content.trim();
        if trimmed.is_empty() {
            continue;
        }
        let snippet: String = trimmed
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();
        if snippet.is_empty() {
            continue;
        }
        match msg.role {
            Role::User => {
                if tasks.len() < 4 {
                    tasks.push(format!("- {snippet}"));
                }
            }
            Role::Assistant => {
                if decisions.len() < 4 {
                    decisions.push(format!("- {snippet}"));
                }
            }
            Role::System | Role::Tool => {}
        }
        for att in &msg.attachments {
            if references.len() < 6 {
                references.push(format!("- `{}`", att.name));
            }
        }
    }

    let mut out = format!(
        "### Compacted Branch Summary ({} earlier messages preserved in Branch Map)\n\n",
        path.len()
    );
    out.push_str("## Key Decisions\n");
    if decisions.is_empty() {
        out.push_str("- Continuing from earlier conversation context.\n");
    } else {
        for item in decisions {
            out.push_str(&item);
            out.push('\n');
        }
    }
    out.push_str("\n## Open Tasks\n");
    if tasks.is_empty() {
        out.push_str("- Ready for next follow-up.\n");
    } else {
        for item in tasks {
            out.push_str(&item);
            out.push('\n');
        }
    }
    out.push_str("\n## Code/File References\n");
    if references.is_empty() {
        out.push_str("- No attached files.\n");
    } else {
        for item in references {
            out.push_str(&item);
            out.push('\n');
        }
    }
    out
}

async fn handle_compact_branch(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    pivot_message_id: Option<MessageId>,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    params: ModelParams,
) {
    if state.shutdown.is_cancelled() || state.is_conversation_deleted(conversation_id) {
        if !state.shutdown.is_cancelled() {
            state.emit(CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason: "Conversation was deleted before compaction started.".into(),
            });
        }
        return;
    }

    state.flush_dirty_active_streams().await;
    let cached = state.cached_tree_clone(conversation_id);
    let store = Arc::clone(&state.store);
    let state_for_overlay = Arc::clone(state);

    let snapshot = match tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        state_for_overlay.overlay_live_stream_onto_tree(conversation_id, &mut tree);
        let pivot = pivot_message_id.or(tree.conversation().active_leaf);
        let path: Vec<Message> = pivot
            .map(|leaf| tree.active_path(leaf).into_iter().cloned().collect())
            .unwrap_or_default();
        Ok::<_, shale_store::StoreError>(path)
    })
    .await
    {
        Ok(Ok(path)) => path,
        Ok(Err(err)) => {
            let reason = format!("{err}");
            state.emit(CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason: reason.clone(),
            });
            state.notify(NotificationLevel::Error, "Compaction Failed", reason);
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "compact branch load panicked");
            state.emit(CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason: "Compaction worker task failed while loading branch.".into(),
            });
            return;
        }
    };

    if snapshot.is_empty() {
        let reason = "The active branch has no messages to summarize.".to_owned();
        state.emit(CoreEvent::BranchCompactionFailed {
            conversation_id,
            reason: reason.clone(),
        });
        state.notify(NotificationLevel::Info, "Nothing to Compact", reason);
        return;
    }

    let path_refs: Vec<&Message> = snapshot.iter().collect();
    let tokens_before = estimate_context_usage(&path_refs, 0).used_tokens;
    let compacted_count = snapshot.len();
    let compaction_prompt = build_compaction_prompt(&path_refs);

    let summary_params = ModelParams {
        temperature: Some(0.2),
        max_tokens: Some(params.max_tokens.unwrap_or(1024).min(1024)),
        ..ModelParams::default()
    };

    let summary_text = collect_provider_completion(
        state,
        provider_id,
        provider,
        &model_id,
        compaction_prompt,
        summary_params,
        Duration::from_secs(30),
    )
    .await
    .map(|s| s.trim().to_owned())
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| build_offline_compaction_summary(&snapshot));

    // Guard against conversation deletion or app shutdown while the provider summary was in flight.
    if state.shutdown.is_cancelled() || state.is_conversation_deleted(conversation_id) {
        if !state.shutdown.is_cancelled() {
            state.emit(CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason: "Conversation was deleted while compaction was in progress.".into(),
            });
        }
        return;
    }

    // Insert the compacted summary as a fresh sibling root `Role::System` message (`parent_id: None`)
    // so 100% of original messages remain untouched and recoverable in the Branch Map, while
    // every provider (Anthropic, Gemini, OpenAI, etc.) preserves the summary via `system_text`
    // rather than dropping leading assistant turns before the first user turn.
    let epoch = state.tree_cache_epoch();
    let cached = state.cached_tree_clone(conversation_id);
    let store = Arc::clone(&state.store);

    match tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        let summary_msg = Message::system(conversation_id, None, summary_text);
        let summary_id = tree.insert_message(summary_msg.clone())?;
        store.insert_message(&summary_msg)?;
        store.set_active_leaf(conversation_id, Some(summary_id))?;
        let new_path = tree.active_path(summary_id);
        let tokens_after = estimate_context_usage(&new_path, 0).used_tokens;
        Ok::<_, shale_store::StoreError>((tree, summary_msg, summary_id, tokens_after))
    })
    .await
    {
        Ok(Ok((tree, summary_msg, summary_message_id, tokens_after))) => {
            if state.shutdown.is_cancelled() || state.is_conversation_deleted(conversation_id) {
                return;
            }
            let updated_conv = tree.conversation().clone();
            state.cache_tree_if_fresh(tree, epoch);
            // Use conversation-scoped incremental events instead of `ConversationLoaded` so
            // navigating to another conversation while compaction was in flight is not hijacked.
            state.emit(CoreEvent::MessageAdded {
                conversation_id,
                message: Box::new(summary_msg),
            });
            state.emit(CoreEvent::ConversationUpdated {
                conversation: updated_conv,
            });
            state.emit(CoreEvent::BranchCompacted {
                conversation_id,
                summary_message_id,
                compacted_count,
                tokens_before,
                tokens_after,
            });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
            state.notify(
                NotificationLevel::Success,
                "Branch Compacted",
                format!(
                    "Summarized {compacted_count} messages ({tokens_before} -> {tokens_after} est. tokens). Original branch preserved in Branch Map."
                ),
            );
        }
        Ok(Err(err)) => {
            let reason = format!("{err}");
            state.emit(CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason: reason.clone(),
            });
            state.notify(NotificationLevel::Error, "Compaction Failed", reason);
        }
        Err(err) => {
            tracing::error!(error = %err, "compact branch persist panicked");
            state.emit(CoreEvent::BranchCompactionFailed {
                conversation_id,
                reason: "Compaction worker task failed while saving summary.".into(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_preset_matches_by_keychain_slug_url_and_display_name() {
        // Match via `provider:<slug>` even when base_url is customized (e.g. proxy or loopback).
        let groq_proxy = ProviderConfig {
            id: ProviderId::new(),
            kind: ProviderKind::OpenAiCompatible,
            display_name: "My Fast Gateway".into(),
            base_url: "http://127.0.0.1:8787/v1".into(),
            enabled: true,
            keychain_account: "provider:groq".into(),
        };
        let preset = resolve_preset_for_config(&groq_proxy).expect("match by keychain slug");
        assert_eq!(preset.id, "groq");
        assert_eq!(preset.api_key_env_hint, "GROQ_API_KEY");

        // Match via base_url when keychain_account is custom.
        let deepseek_by_url = ProviderConfig {
            id: ProviderId::new(),
            kind: ProviderKind::OpenAiCompatible,
            display_name: "Custom Label".into(),
            base_url: "https://api.deepseek.com/v1".into(),
            enabled: true,
            keychain_account: "custom:ds".into(),
        };
        let ds_preset = resolve_preset_for_config(&deepseek_by_url).expect("match by base_url");
        assert_eq!(ds_preset.id, "deepseek");
        assert_eq!(ds_preset.api_key_env_hint, "DEEPSEEK_API_KEY");
    }

    #[test]
    fn resolve_export_path_roots_relative_paths_and_blocks_traversal() {
        let base = std::env::temp_dir().join("shale-exports-test");

        let bare = resolve_export_path(
            "conversation.md",
            "My Chat",
            ExportFormat::Markdown,
            Some(&base),
        )
        .expect("bare relative path resolves under base dir");
        assert_eq!(bare, base.join("conversation.md"));

        let synthesized = resolve_export_path(
            "",
            "Rust Async: Pin<T> & Unpin!",
            ExportFormat::Json,
            Some(&base),
        )
        .expect("empty path synthesizes sanitized filename");
        assert_eq!(synthesized, base.join("rust-async-pint-unpin.json"));

        let abs_target = std::env::temp_dir().join("shale-export-abs.md");
        let abs = resolve_export_path(
            &abs_target.to_string_lossy(),
            "Ignored",
            ExportFormat::Markdown,
            Some(&base),
        )
        .expect("absolute path preserved");
        assert_eq!(abs, abs_target);

        assert!(
            resolve_export_path("../escape.md", "Title", ExportFormat::Markdown, Some(&base))
                .is_err()
        );
        assert!(
            resolve_export_path("bad\0name.md", "Title", ExportFormat::Markdown, Some(&base))
                .is_err()
        );
    }

    #[test]
    fn resolve_cancelled_usage_estimates_partial_output_and_preserves_provider_usage() {
        let conv_id = ConversationId::new();
        let mut msg = Message::assistant(
            conv_id,
            None,
            ProviderKind::OpenAiCompatible,
            "mock-model",
            "This is a partially streamed assistant response that was cancelled mid-stream.",
            MessageStatus::Cancelled,
        );
        msg.reasoning = Some("Let me break down the problem step by step.".into());

        // 1) No provider usage -> estimates output + reasoning tokens.
        let est = resolve_cancelled_usage(None, &msg).expect("should estimate partial usage");
        assert_eq!(est.input_tokens, 0);
        assert!(est.output_tokens > 0);
        assert!(est.reasoning_tokens > 0);
        assert!(est.output_tokens >= est.reasoning_tokens);

        // 2) Provider sent input tokens early with output_tokens == 0 (e.g. Anthropic message_start).
        let partial_provider = TokenUsage {
            input_tokens: 180,
            output_tokens: 0,
            reasoning_tokens: 0,
            cached_tokens: 40,
            cache_creation_tokens: 0,
        };
        let filled =
            resolve_cancelled_usage(Some(partial_provider), &msg).expect("should fill output");
        assert_eq!(filled.input_tokens, 180);
        assert_eq!(filled.cached_tokens, 40);
        assert_eq!(filled.output_tokens, est.output_tokens);
        assert_eq!(filled.reasoning_tokens, est.reasoning_tokens);

        // 3) Provider already sent non-zero output_tokens -> preserved verbatim.
        let exact_provider = TokenUsage {
            input_tokens: 180,
            output_tokens: 99,
            reasoning_tokens: 12,
            cached_tokens: 0,
            cache_creation_tokens: 0,
        };
        assert_eq!(
            resolve_cancelled_usage(Some(exact_provider), &msg),
            Some(exact_provider)
        );

        // 4) Cancelled before any text or reasoning arrived -> returns None.
        let empty = Message::assistant(
            conv_id,
            None,
            ProviderKind::OpenAiCompatible,
            "mock-model",
            "",
            MessageStatus::Cancelled,
        );
        assert_eq!(resolve_cancelled_usage(None, &empty), None);
    }

    #[test]
    fn select_provider_config_default_kind_is_deterministic() {
        for &kind in ProviderKind::ALL {
            let (k1, cfg1) =
                select_provider_config(&[], None, kind).expect("default fallback config");
            let (k2, cfg2) =
                select_provider_config(&[], None, kind).expect("default fallback config");
            assert_eq!(k1, ProviderCacheKey::DefaultKind(kind));
            assert_eq!(k1, k2);
            assert_eq!(
                cfg1, cfg2,
                "DefaultKind fallback config must be deterministic so cache lookups hit"
            );
        }
    }

    fn test_engine_state() -> (Arc<EngineState>, mpsc::UnboundedReceiver<CoreEvent>) {
        let secrets: Arc<dyn SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("in-memory store"));
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (hotkey_daemon, _hotkey_rx) = crate::hotkey::HotkeyDaemon::new(Box::new(
            crate::hotkey::HeadlessBackend::for_platform(crate::hotkey::Platform::current()),
        ));
        let (event_broadcast_tx, _) = broadcast::channel(64);
        let state = Arc::new(EngineState {
            store,
            secrets,
            mcp: Arc::new(McpManager::new()),
            event_tx,
            event_broadcast_tx,
            config: EngineConfig::default(),
            shutdown: CancellationToken::new(),
            streams: Mutex::new(StreamRegistry::new()),
            tree_cache: Mutex::new(TreeCache::new(MAX_CACHED_TREES)),
            lanes: Arc::new(KeyedLaneMap::new()),
            background_tasks: Mutex::new(BackgroundTaskRegistry::new()),
            active_background_task_count: Arc::new(AtomicUsize::new(0)),
            search: SearchCoordinator::new(),
            selection_seq: AtomicU64::new(0),
            active_arenas: Mutex::new(HashMap::new()),
            active_arena_count: Arc::new(AtomicUsize::new(0)),
            active_quick_ask: Mutex::new(None),
            model_catalog: Mutex::new(HashMap::new()),
            model_catalog_by_provider: Mutex::new(HashMap::new()),
            provider_cache: Mutex::new(ProviderClientCache::default()),
            http_client_pool: Arc::new(HttpClientPool::new()),
            saved_always_allow: Mutex::new(Vec::new()),
            preferences: Mutex::new(AppPreferences::default()),
            manually_renamed_conversations: Mutex::new(BoundedConversationSet::new(
                MAX_MANUALLY_RENAMED_CONVERSATIONS,
            )),
            budget_alert_state: Mutex::new(BudgetAlertState::default()),
            active_cost_period: Mutex::new(CostPeriod::Last30Days),
            cost_cache: Mutex::new(None),
            hotkey_daemon: Arc::new(Mutex::new(hotkey_daemon)),
            rss_bytes: Arc::new(AtomicU64::new(0)),
        });
        (state, event_rx)
    }

    #[test]
    fn finalize_stream_and_emit_updates_cache_before_clearing_active_and_emitting() {
        let (state, mut event_rx) = test_engine_state();
        let conv = Conversation::new("Stream Race Test");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);
        let user_msg = Message::user(conv_id, None, "Hello");
        let user_id = tree.insert_message(user_msg).expect("insert user");
        let asst_streaming = Message::assistant(
            conv_id,
            Some(user_id),
            ProviderKind::OpenAiCompatible,
            "gpt-4.1",
            "",
            MessageStatus::Streaming,
        );
        let asst_id = tree
            .insert_message(asst_streaming.clone())
            .expect("insert streaming assistant");
        state.cache_tree(tree);

        let suppress = Arc::new(AtomicBool::new(false));
        let (done_tx, _done_rx) = watch::channel(false);
        state.register_conversation_stream(
            conv_id,
            asst_id,
            CancellationToken::new(),
            done_tx,
            Arc::clone(&suppress),
            Arc::new(AsyncMutex::new(())),
        );

        let mut terminal_snapshot = asst_streaming;
        terminal_snapshot.content = "Final complete answer".into();
        terminal_snapshot.status = MessageStatus::Complete;

        // Hold `tree_cache` while another thread runs `finalize_stream_and_emit`.
        // Because `finalize_stream_and_emit` must update `tree_cache` BEFORE removing
        // `reg.active` and emitting `StreamFinished`, no event may be emitted and
        // `streams` must remain locked until `tree_cache` is released.
        let cache_guard = state.tree_cache.lock().expect("lock tree_cache");
        let state_bg = Arc::clone(&state);
        let suppress_bg = Arc::clone(&suppress);
        let handle = std::thread::spawn(move || {
            state_bg.finalize_stream_and_emit(
                conv_id,
                asst_id,
                &suppress_bg,
                &terminal_snapshot,
                CoreEvent::StreamFinished {
                    conversation_id: conv_id,
                    message_id: asst_id,
                    status: MessageStatus::Complete,
                    usage: None,
                    latency: None,
                },
            )
        });

        std::thread::sleep(Duration::from_millis(30));
        assert!(
            event_rx.try_recv().is_err(),
            "StreamFinished must not be emitted before tree_cache is updated"
        );
        assert!(
            state.streams.try_lock().is_err(),
            "streams lock must still be held while awaiting tree_cache update"
        );

        drop(cache_guard);
        let emitted = handle.join().expect("join finalize thread");
        assert!(emitted);

        let ev = event_rx
            .try_recv()
            .expect("StreamFinished must be emitted once tree_cache is updated");
        assert!(matches!(
            ev,
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                status: MessageStatus::Complete,
                ..
            } if conversation_id == conv_id && message_id == asst_id
        ));
        assert!(
            !state
                .streams
                .lock()
                .expect("lock streams")
                .active
                .contains_key(&conv_id),
            "active stream must be removed after finalization"
        );

        let (cached_tree, _epoch) = state.take_cached_tree(conv_id);
        let cached_msg = cached_tree
            .expect("tree must remain cached")
            .get(asst_id)
            .expect("assistant message in cache")
            .clone();
        assert_eq!(cached_msg.status, MessageStatus::Complete);
        assert_eq!(cached_msg.content, "Final complete answer");

        // Suppressed finalization must remove active stream, skip cache update, and emit nothing.
        let mut suppressed_tree = ConversationTree::new(Conversation::new("Suppressed"));
        let sup_conv_id = suppressed_tree.conversation().id;
        let sup_asst = Message::assistant(
            sup_conv_id,
            None,
            ProviderKind::OpenAiCompatible,
            "gpt-4.1",
            "",
            MessageStatus::Streaming,
        );
        let sup_asst_id = suppressed_tree
            .insert_message(sup_asst.clone())
            .expect("insert suppressed assistant");
        state.cache_tree(suppressed_tree);

        let sup_flag = Arc::new(AtomicBool::new(true));
        let (done_tx2, _done_rx2) = watch::channel(false);
        state.register_conversation_stream(
            sup_conv_id,
            sup_asst_id,
            CancellationToken::new(),
            done_tx2,
            Arc::clone(&sup_flag),
            Arc::new(AsyncMutex::new(())),
        );
        let mut sup_terminal = sup_asst;
        sup_terminal.status = MessageStatus::Complete;
        sup_terminal.content = "Should not be cached".into();
        let sup_emitted = state.finalize_stream_and_emit(
            sup_conv_id,
            sup_asst_id,
            &sup_flag,
            &sup_terminal,
            CoreEvent::StreamFinished {
                conversation_id: sup_conv_id,
                message_id: sup_asst_id,
                status: MessageStatus::Complete,
                usage: None,
                latency: None,
            },
        );
        assert!(!sup_emitted);
        assert!(event_rx.try_recv().is_err());
        assert!(
            !state
                .streams
                .lock()
                .expect("lock streams")
                .active
                .contains_key(&sup_conv_id)
        );
        let (sup_cached, _) = state.take_cached_tree(sup_conv_id);
        assert_eq!(
            sup_cached
                .expect("suppressed tree present")
                .get(sup_asst_id)
                .expect("msg present")
                .status,
            MessageStatus::Streaming
        );
    }

    #[tokio::test]
    async fn create_and_fork_conversation_respect_tree_cache_epoch_guards() {
        let (state, _event_rx) = test_engine_state();
        let folder = Folder::new("Temp Folder", 0);
        let folder_id = folder.id;
        state.store.create_folder(&folder).expect("create folder");

        let preset = AssistantPreset {
            id: PresetId::new(),
            name: "Temp Preset".into(),
            description: String::new(),
            icon: "sparkles".into(),
            system_prompt: "You are helpful.".into(),
            default_provider: None,
            default_model: None,
            default_params: ModelParams::default(),
            enabled_mcp_servers: Vec::new(),
            hotkey_slot: None,
        };
        let preset_id = preset.id;
        state.store.upsert_preset(&preset).expect("upsert preset");

        // 1. Fresh epoch: handle_create_conversation caches the created tree.
        let mut conv = Conversation::new("Fresh Create");
        conv.folder_id = Some(folder_id);
        conv.preset_id = Some(preset_id);
        let conv_id = conv.id;
        handle_create_conversation(&state, conv).await;
        let cached = state
            .cached_tree_clone(conv_id)
            .expect("fresh create should populate tree_cache");
        assert_eq!(cached.conversation().folder_id, Some(folder_id));
        assert_eq!(cached.conversation().preset_id, Some(preset_id));

        // 2. Stale epoch (concurrent DeleteFolder): cache_tree_if_fresh refuses stale insert.
        let epoch_before_folder_delete = state.tree_cache_epoch();
        state.clear_cached_folder(folder_id);
        let mut stale_created = Conversation::new("Stale Create");
        stale_created.folder_id = Some(folder_id);
        let stale_created_id = stale_created.id;
        state.cache_tree_if_fresh(
            ConversationTree::new(stale_created),
            epoch_before_folder_delete,
        );
        assert!(
            state.cached_tree_clone(stale_created_id).is_none(),
            "stale created tree with deleted folder_id must not enter tree_cache"
        );

        // 3. Stale epoch (concurrent DeletePreset): cache_tree_if_fresh refuses stale fork insert.
        let epoch_before_preset_delete = state.tree_cache_epoch();
        state.clear_cached_preset(preset_id);
        let mut stale_forked = Conversation::new("Stale Fork");
        stale_forked.preset_id = Some(preset_id);
        let stale_forked_id = stale_forked.id;
        state.cache_tree_if_fresh(
            ConversationTree::new(stale_forked),
            epoch_before_preset_delete,
        );
        assert!(
            state.cached_tree_clone(stale_forked_id).is_none(),
            "stale forked tree with deleted preset_id must not enter tree_cache"
        );

        // 4. Fresh epoch: handle_fork_conversation caches the forked tree.
        let mut src_conv = Conversation::new("Source Chat");
        src_conv.folder_id = Some(folder_id);
        let src_id = src_conv.id;
        let mut src_tree = ConversationTree::new(src_conv);
        let u_id = src_tree
            .insert_message(Message::user(src_id, None, "Pivot"))
            .expect("insert pivot");
        state.store.save_tree(&src_tree).expect("save source tree");
        state.cache_tree(src_tree);

        handle_fork_conversation(&state, src_id, u_id, Some("Forked Chat".into())).await;
        let forked_id = state
            .store
            .list_conversations()
            .expect("list convs")
            .into_iter()
            .find(|c| c.title == "Forked Chat")
            .expect("forked conversation persisted")
            .id;
        assert!(
            state.cached_tree_clone(forked_id).is_some(),
            "fresh fork should populate tree_cache"
        );
    }

    #[tokio::test]
    async fn prompt_template_handlers_persist_and_emit_events() {
        let (state, mut event_rx) = test_engine_state();

        let custom = PromptTemplate::new(
            "/release",
            "Release Notes",
            "Summarize changes for {{version|default=v1.0}} on {{date}}.",
        );
        handle_save_prompt_template(&state, custom).await;

        let ev = event_rx.recv().await.expect("PromptTemplatesUpdated");
        match ev {
            CoreEvent::PromptTemplatesUpdated { templates } => {
                assert!(templates.iter().any(|t| t.command == "/release"));
            }
            other => panic!("expected PromptTemplatesUpdated, got {other:?}"),
        }

        handle_record_prompt_template_use(&state, "/release".into()).await;
        let ev = event_rx
            .recv()
            .await
            .expect("PromptTemplatesUpdated after use");
        match ev {
            CoreEvent::PromptTemplatesUpdated { templates } => {
                let rel = templates
                    .iter()
                    .find(|t| t.command == "/release")
                    .expect("/release present");
                assert_eq!(rel.use_count, 1);
            }
            other => panic!("expected PromptTemplatesUpdated, got {other:?}"),
        }

        handle_delete_prompt_template(&state, "/release".into()).await;
        let ev = event_rx
            .recv()
            .await
            .expect("PromptTemplatesUpdated after delete");
        match ev {
            CoreEvent::PromptTemplatesUpdated { templates } => {
                assert!(templates.iter().all(|t| t.command != "/release"));
            }
            other => panic!("expected PromptTemplatesUpdated, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn keyed_lane_map_reclaims_idle_conversation_queues_and_shrinks_after_burst() {
        let lanes = Arc::new(KeyedLaneMap::new());
        let shutdown = CancellationToken::new();

        // 1. Preserve FIFO ordering within a single conversation lane and reclaim once drained.
        let ordered_conv = ConversationId::new();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        for step in 0..5usize {
            let obs = Arc::clone(&observed);
            lanes.enqueue(LaneKey::Conversation(ordered_conv), &shutdown, async move {
                tokio::task::yield_now().await;
                obs.lock().expect("lock observed").push(step);
            });
        }
        lanes.enqueue(LaneKey::Conversation(ordered_conv), &shutdown, async move {
            let _ = done_tx.send(());
        });
        done_rx.await.expect("ordered lane drained");
        tokio::time::timeout(Duration::from_secs(2), async {
            while lanes.active_lane_count() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("idle conversation lane must be reclaimed");
        assert_eq!(
            *observed.lock().expect("lock observed"),
            vec![0, 1, 2, 3, 4],
            "FIFO ordering must be preserved per conversation"
        );

        // 2. Burst 200 distinct conversation lanes concurrently so the backing HashMap grows
        //    past MAX_IDLE_LANE_CAPACITY, then verify all entries reclaim and capacity shrinks.
        let (go_tx, go_rx) = watch::channel(false);
        let completed = Arc::new(AtomicUsize::new(0));
        let burst = 200usize;
        for _ in 0..burst {
            let cid = ConversationId::new();
            let mut rx = go_rx.clone();
            let done = Arc::clone(&completed);
            lanes.enqueue(LaneKey::Conversation(cid), &shutdown, async move {
                let _ = rx.wait_for(|&go| go).await;
                done.fetch_add(1, Ordering::Relaxed);
            });
        }
        assert_eq!(lanes.active_lane_count(), burst);
        let _ = go_tx.send(true);

        tokio::time::timeout(Duration::from_secs(3), async {
            while completed.load(Ordering::Relaxed) < burst || lanes.active_lane_count() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all burst conversation lanes must drain and reclaim");

        assert_eq!(lanes.active_lane_count(), 0);
        // HashMap bucket sizing rounds up to a power-of-two load factor; shrinking to
        // MAX_IDLE_LANE_CAPACITY (64) keeps idle capacity bounded well below the burst peak.
        assert!(
            lanes.queue_capacity() <= MAX_IDLE_LANE_CAPACITY * 2,
            "expected idle lane map capacity to shrink after burst, got {}",
            lanes.queue_capacity()
        );

        // 3. A panicking task in a lane must still reclaim the lane (or continue queued work).
        let panic_conv = ConversationId::new();
        let (after_panic_tx, after_panic_rx) = tokio::sync::oneshot::channel();
        lanes.enqueue(LaneKey::Conversation(panic_conv), &shutdown, async {
            panic!("intentional lane task panic");
        });
        lanes.enqueue(LaneKey::Conversation(panic_conv), &shutdown, async move {
            let _ = after_panic_tx.send(());
        });
        after_panic_rx
            .await
            .expect("follow-up task must run after panic recovery");
        tokio::time::timeout(Duration::from_secs(2), async {
            while lanes.active_lane_count() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("panicking lane must be reclaimed once follow-up drains");

        // 4. Post-shutdown enqueues must be dropped immediately without creating map entries.
        shutdown.cancel();
        lanes.enqueue(
            LaneKey::Conversation(ConversationId::new()),
            &shutdown,
            async {},
        );
        assert_eq!(lanes.active_lane_count(), 0);
    }

    #[tokio::test]
    async fn long_lived_engine_maps_stay_bounded_and_prune_deleted_entries() {
        let (state, _event_rx) = test_engine_state();

        // 1. Deleted tombstones and manually-renamed conversation sets stay strictly bounded.
        let first_deleted = ConversationId::new();
        {
            let mut reg = state.streams.lock().expect("lock streams");
            reg.deleted_conversations.insert(first_deleted);
            for _ in 0..(MAX_DELETED_CONVERSATION_TOMBSTONES + 128) {
                reg.deleted_conversations.insert(ConversationId::new());
            }
            assert_eq!(
                reg.deleted_conversations.len(),
                MAX_DELETED_CONVERSATION_TOMBSTONES
            );
            assert!(
                !reg.deleted_conversations.contains(&first_deleted),
                "oldest tombstone should be evicted once capacity is exceeded"
            );
        }

        // Manually rename a conversation to the fallback-looking title "New Chat",
        // evict it from the bounded in-memory fast-path set via >1,024 subsequent
        // renames, then send a message with auto-title enabled and verify the
        // durably persisted manual title is NOT overwritten in SQLite.
        assert_ne!(
            state.current_preferences().auto_title_mode,
            AutoTitleMode::Off,
            "auto-title must be enabled for manual-rename eviction regression test"
        );
        let first_conv = Conversation::new("Initial Title");
        let first_renamed = first_conv.id;
        state
            .store
            .create_conversation(&first_conv)
            .expect("create first conversation");
        handle_rename_conversation(&state, first_renamed, "New Chat".into()).await;
        assert!(state.is_manually_renamed(first_renamed));
        assert!(
            state
                .store
                .is_conversation_title_manually_set(first_renamed)
                .expect("read manual title flag")
        );

        for _ in 0..(MAX_MANUALLY_RENAMED_CONVERSATIONS + 128) {
            state.mark_manually_renamed(ConversationId::new());
        }
        assert_eq!(
            state
                .manually_renamed_conversations
                .lock()
                .expect("lock renamed")
                .len(),
            MAX_MANUALLY_RENAMED_CONVERSATIONS
        );
        assert!(
            !state.is_manually_renamed(first_renamed),
            "in-memory fast-path set must evict oldest entries at capacity"
        );

        handle_send_message(
            &state,
            first_renamed,
            None,
            "Please explain how Rust borrow checking works with lifetimes.".into(),
            Vec::new(),
            None,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514".into(),
            ModelParams::default(),
            false,
        )
        .await;
        state
            .cancel_and_drain_conversation_stream(first_renamed, None, false, "test cleanup")
            .await;
        assert_eq!(
            state
                .store
                .get_conversation(first_renamed)
                .expect("load first_renamed after send")
                .title,
            "New Chat",
            "auto-titling must not overwrite a manually chosen 'New Chat' title after FIFO eviction"
        );
        assert_eq!(
            state
                .cached_tree_clone(first_renamed)
                .map(|t| t.conversation().title.clone())
                .as_deref(),
            Some("New Chat")
        );

        // Control: an untouched conversation created with "New Chat" still auto-titles on send.
        let auto_conv = Conversation::new("New Chat");
        let auto_conv_id = auto_conv.id;
        state
            .store
            .create_conversation(&auto_conv)
            .expect("create auto conversation");
        handle_send_message(
            &state,
            auto_conv_id,
            None,
            "Please explain how Rust borrow checking works with lifetimes.".into(),
            Vec::new(),
            None,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514".into(),
            ModelParams::default(),
            false,
        )
        .await;
        state
            .cancel_and_drain_conversation_stream(auto_conv_id, None, false, "test cleanup")
            .await;
        let auto_titled = state
            .store
            .get_conversation(auto_conv_id)
            .expect("load auto_conv after send")
            .title;
        assert_ne!(
            auto_titled, "New Chat",
            "untouched 'New Chat' conversation should still auto-title on send"
        );

        // Deleting a conversation clears its manually_renamed entry immediately.
        let conv = Conversation::new("Temp Chat");
        let conv_id = conv.id;
        state
            .store
            .create_conversation(&conv)
            .expect("create conversation");
        handle_rename_conversation(&state, conv_id, "Renamed Temp Chat".into()).await;
        assert!(state.is_manually_renamed(conv_id));
        handle_delete_conversation(&state, conv_id).await;
        assert!(!state.is_manually_renamed(conv_id));

        // 2. model_catalog_by_provider prunes deleted/orphaned provider IDs on reload.
        let orphan_provider_id = ProviderId::new();
        {
            let mut by_id = state
                .model_catalog_by_provider
                .lock()
                .expect("lock model_catalog_by_provider");
            by_id.insert(orphan_provider_id, Vec::new());
            assert!(by_id.contains_key(&orphan_provider_id));
        }
        state.emit_providers_updated().await;
        assert!(
            !state
                .model_catalog_by_provider
                .lock()
                .expect("lock model_catalog_by_provider")
                .contains_key(&orphan_provider_id),
            "deleted/non-existent provider IDs must be pruned from model_catalog_by_provider"
        );

        // 3. ProviderClientCache clears entries and shrinks excess capacity on invalidation.
        {
            let mut cache = state.provider_cache.lock().expect("lock provider_cache");
            cache.entries.reserve(256);
            cache.in_flight.reserve(256);
        }
        state.invalidate_provider_cache();
        {
            let cache = state.provider_cache.lock().expect("lock provider_cache");
            assert!(cache.entries.is_empty());
            assert!(cache.in_flight.is_empty());
            assert!(cache.entries.capacity() <= MAX_IDLE_PROVIDER_CACHE_CAPACITY * 2);
            assert!(cache.in_flight.capacity() <= MAX_IDLE_PROVIDER_CACHE_CAPACITY * 2);
        }

        // 4. active_arenas reclaims completed/dropped sessions and resets active_arena_count.
        let cols = vec![
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default()),
            ArenaColumn::new(
                ProviderKind::Anthropic,
                "claude-opus-4-7",
                ModelParams::default(),
            ),
        ];
        let arena_session = ArenaSession::new("Compare models", cols).expect("arena session");
        let session_id = arena_session.id;
        {
            let mut arenas = state.active_arenas.lock().expect("lock active_arenas");
            arenas.reserve(128);
            arenas.insert(
                session_id,
                ArenaRun {
                    session: arena_session,
                    cancel: CancellationToken::new(),
                    remaining_columns: 2,
                    persist_lock: Arc::new(AsyncMutex::new(())),
                },
            );
            state.sync_active_arena_count(arenas.len());
        }
        assert_eq!(state.active_arena_count.load(Ordering::Relaxed), 1);
        {
            let _g1 = ArenaColumnGuard {
                state: Arc::clone(&state),
                session_id,
                finished: false,
            };
            let _g2 = ArenaColumnGuard {
                state: Arc::clone(&state),
                session_id,
                finished: false,
            };
        }
        assert_eq!(state.active_arena_count.load(Ordering::Relaxed), 0);
        let arenas = state.active_arenas.lock().expect("lock active_arenas");
        assert!(arenas.is_empty());
        assert!(arenas.capacity() <= MAX_IDLE_ARENA_CAPACITY * 2);
    }
}
