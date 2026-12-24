//! Asynchronous background engine decoupling GPUI UI views from all I/O.
//!
//! [`ShaleEngine`] owns the SQLite [`Store`], OS keychain [`SecretStore`],
//! [`McpManager`], active LLM stream [`CancellationToken`]s, and active Arena
//! sessions on a dedicated Tokio multi-thread runtime. The UI communicates
//! exclusively via [`AppCommand`] and [`CoreEvent`] channels.

mod arena;
mod assistant_stream;
mod attachments;
mod bootstrap;
mod compaction;
mod conversations;
mod costs;
mod dispatch;
mod image_metadata;
mod import_export;
mod knowledge;
mod mcp;
mod models;
mod providers;
mod quick_ask;
mod scheduler;
mod secret_upgrade;
mod settings;
mod stream_recovery;
mod streaming;
mod titles;
mod tree_cache;
mod turns;
mod web_tools;

#[cfg(test)]
mod panic_tests;
#[cfg(test)]
mod tests;

pub use mcp::{clear_pause_after_tool_persist, pause_after_tool_persist};
pub use settings::persisted_quick_ask_shortcut;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use shale_core::{
    AppCommand, AppPreferences, ArenaSessionId, ConversationId, CoreEvent, CostPeriod, ModelInfo,
    NotificationLevel, ProviderId, ProviderKind, SecretStore, WindowId,
};
use shale_mcp::{McpManager, ToolOutputBudget};
use shale_providers::{DEFAULT_COALESCE_WINDOW, HttpClientPool, LocalRuntimeTarget};
use shale_store::{MemorySecretStore, Store, default_secret_store};
use tokio::runtime::{Builder as RuntimeBuilder, Handle as RuntimeHandle, Runtime};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::diagnostics::PanicNotice;
use crate::event_channel::{CoreEventReceiver, CoreEventSender, core_event_channel};
use crate::hotkey::HotkeyRequestSender;
use crate::rss::sample_process_rss_bytes;

use self::arena::ArenaRun;
use self::bootstrap::run_engine_loop;
use self::costs::{BudgetAlertState, CostSummaryCache};
use self::mcp::SavedAlwaysAllow;
use self::models::initial_model_catalog_map;
use self::providers::ProviderClientCache;
use self::quick_ask::QuickAskRun;
use self::scheduler::{
    BackgroundTaskRegistry, KeyedLaneMap, LaneKey, SearchCoordinator, run_search_worker,
};
use self::streaming::StreamRegistry;
use self::tree_cache::TreeCache;

/// Capacity of the multi-window [`CoreEvent`] broadcast fan-out channel.
const EVENT_BROADCAST_CAPACITY: usize = 2048;

/// Commands that can wait for the engine loop. The loop only hands commands on, so
/// more than a few wait only if the engine gets no processor time at all.
const COMMAND_CAPACITY: usize = 1024;

/// Slots of [`COMMAND_CAPACITY`] that only [urgent](is_urgent) commands may use.
const COMMAND_SLOTS_FOR_URGENT: usize = 64;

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

/// Shown on a response whose streaming task panicked.
const STREAM_PANIC_ERROR: &str =
    "An internal error interrupted this response. The text received so far was kept.";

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
    /// Optional base64 minisign public key replacing the compiled-in release
    /// signing key (used in tests, which sign mock releases with throwaway keys).
    pub update_public_key_override: Option<String>,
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
    /// Optional base URL replacing the selected web search backend's endpoint
    /// (used in tests against local loopback mock servers).
    pub web_search_endpoint_override: Option<String>,
    /// Treats every endpoint as able to run provider-native web search (used in
    /// tests against local loopback mock servers).
    pub force_native_web_search_support: bool,
    /// Channel to the app's single global hotkey daemon. The engine never owns a
    /// daemon itself; when `None` (headless or tests), hotkey commands report an
    /// inactive status.
    pub hotkey_requests: Option<HotkeyRequestSender>,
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
            update_public_key_override: None,
            local_discovery_targets: None,
            export_dir_override: None,
            quick_ask_mode: false,
            tool_output_budget: None,
            web_search_endpoint_override: None,
            force_native_web_search_support: false,
            hotkey_requests: None,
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

    /// Sets the minisign public key trusted to sign the release checksum manifest.
    #[must_use]
    pub fn with_update_public_key(mut self, public_key: impl Into<String>) -> Self {
        self.update_public_key_override = Some(public_key.into());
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

/// An [`AppCommand`] tagged with the window that issued it.
struct WindowCommand {
    /// `None` for the primary window (and single-window callers such as tests).
    window_id: Option<WindowId>,
    command: AppCommand,
}

/// Identifies one selection within one window, so that a pending load can tell
/// whether the same window has since moved on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SelectionToken {
    window_id: Option<WindowId>,
    seq: u64,
}

/// Whether `command` may use the last slots of a nearly full queue.
///
/// These answer, stop or repair something that already runs, or create the conversation
/// that a queued first message waits for.
fn is_urgent(command: &AppCommand) -> bool {
    matches!(
        command,
        AppCommand::ApproveToolCall { .. }
            | AppCommand::DenyToolCall { .. }
            | AppCommand::StopGeneration { .. }
            | AppCommand::StopArena { .. }
            | AppCommand::CancelQuickAsk { .. }
            | AppCommand::SyncWindowState
            | AppCommand::SelectConversation { .. }
            | AppCommand::CreateConversation { .. }
    )
}

/// Counts the commands that a full queue refused, so that windows can repair what they
/// already show as done.
#[derive(Debug, Default)]
pub struct RefusedCommands {
    total: u64,
    /// Value of `total` when a window's [`AppCommand::CreateConversation`] was last refused.
    creations: HashMap<Option<WindowId>, u64>,
}

impl RefusedCommands {
    /// Number of commands refused so far.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.total
    }

    /// Whether `window_id` (`None` is the primary window) had a new conversation refused
    /// after `total` commands had been refused.
    #[must_use]
    pub fn refused_creation_since(&self, window_id: Option<WindowId>, total: u64) -> bool {
        self.creations.get(&window_id).is_some_and(|at| *at > total)
    }

    fn record(&mut self, command: &WindowCommand) {
        self.total += 1;
        if matches!(command.command, AppCommand::CreateConversation { .. }) {
            self.creations.insert(command.window_id, self.total);
        }
    }
}

/// Cloneable, non-blocking sender of [`AppCommand`]s to [`ShaleEngine`].
///
/// All commands share one queue, so a window's commands are carried out in the order in
/// which it sent them.
#[derive(Clone)]
pub struct CommandSender {
    cmd_tx: mpsc::Sender<WindowCommand>,
    refused_tx: watch::Sender<RefusedCommands>,
}

impl CommandSender {
    fn channel() -> (Self, mpsc::Receiver<WindowCommand>) {
        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CAPACITY);
        let refused_tx = watch::Sender::new(RefusedCommands::default());
        (Self { cmd_tx, refused_tx }, cmd_rx)
    }

    /// Enqueues a command issued by the primary window. Never blocks.
    pub fn send(&self, cmd: AppCommand) -> Result<(), Box<mpsc::error::TrySendError<AppCommand>>> {
        self.send_scoped(None, cmd)
    }

    /// Enqueues a command issued by the secondary window `window_id`. Never blocks.
    pub fn send_from_window(
        &self,
        window_id: WindowId,
        cmd: AppCommand,
    ) -> Result<(), Box<mpsc::error::TrySendError<AppCommand>>> {
        self.send_scoped(Some(window_id), cmd)
    }

    fn send_scoped(
        &self,
        window_id: Option<WindowId>,
        command: AppCommand,
    ) -> Result<(), Box<mpsc::error::TrySendError<AppCommand>>> {
        let command = WindowCommand { window_id, command };
        let result = match self.try_send(command) {
            Err(mpsc::error::TrySendError::Full(command)) => self.send_or_record(command),
            result => result,
        };
        result.map_err(|err| {
            Box::new(match err {
                mpsc::error::TrySendError::Full(refused) => {
                    mpsc::error::TrySendError::Full(refused.command)
                }
                mpsc::error::TrySendError::Closed(refused) => {
                    mpsc::error::TrySendError::Closed(refused.command)
                }
            })
        })
    }

    #[expect(
        clippy::result_large_err,
        reason = "the caller boxes the error, which hands the command back"
    )]
    fn try_send(
        &self,
        command: WindowCommand,
    ) -> Result<(), mpsc::error::TrySendError<WindowCommand>> {
        if !is_urgent(&command.command)
            && self.cmd_tx.capacity() <= COMMAND_SLOTS_FOR_URGENT
            && !self.cmd_tx.is_closed()
        {
            return Err(mpsc::error::TrySendError::Full(command));
        }
        self.cmd_tx.try_send(command)
    }

    /// Tries once more and records the refusal under the lock that the engine loop takes
    /// after it has emptied the queue. A refusal can therefore not slip in between, where
    /// nothing would announce it.
    #[expect(
        clippy::result_large_err,
        reason = "the caller boxes the error, which hands the command back"
    )]
    fn send_or_record(
        &self,
        command: WindowCommand,
    ) -> Result<(), mpsc::error::TrySendError<WindowCommand>> {
        let mut result = Ok(());
        self.refused_tx.send_if_modified(|refused| {
            result = self.try_send(command);
            if let Err(mpsc::error::TrySendError::Full(command)) = &result {
                refused.record(command);
            }
            // The engine loop notifies the windows once it can take commands again.
            false
        });
        result
    }
}

/// Handle held by the UI (or tests) to dispatch [`AppCommand`]s to [`ShaleEngine`].
pub struct EngineHandle {
    commands: CommandSender,
    event_broadcast_tx: broadcast::Sender<CoreEvent>,
    rss_bytes: Arc<AtomicU64>,
    active_arena_count: Arc<AtomicUsize>,
    active_background_task_count: Arc<AtomicUsize>,
    shutdown_token: CancellationToken,
    engine_loop_handle: Option<tokio::task::JoinHandle<()>>,
    runtime: Option<Runtime>,
    state: Weak<EngineState>,
    runtime_handle: RuntimeHandle,
}

impl EngineHandle {
    /// Enqueues a primary-window command for off-thread execution. Never blocks.
    pub fn send(&self, cmd: AppCommand) -> Result<(), Box<mpsc::error::TrySendError<AppCommand>>> {
        self.commands.send(cmd)
    }

    /// Clones the underlying command sender (for GPUI view callbacks).
    #[must_use]
    pub fn command_sender(&self) -> CommandSender {
        self.commands.clone()
    }

    /// Reports commands that a full queue refused, once the queue has room again.
    #[must_use]
    pub fn refused_commands(&self) -> watch::Receiver<RefusedCommands> {
        self.commands.refused_tx.subscribe()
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

/// Shared internal state owned by the background Tokio engine loop.
struct EngineState {
    store: Arc<Store>,
    secrets: Arc<dyn SecretStore>,
    mcp: Arc<McpManager>,
    event_tx: CoreEventSender,
    event_broadcast_tx: broadcast::Sender<CoreEvent>,
    config: EngineConfig,
    shutdown: CancellationToken,
    /// Lock order invariant: whenever both `streams` and `tree_cache` are acquired,
    /// always lock `streams` before `tree_cache`.
    streams: Mutex<StreamRegistry>,
    tree_cache: Mutex<TreeCache>,
    /// Runs once, right after the next tree is read from SQLite and before the caller can
    /// cache it, so tests can place a stream's finish exactly inside that window.
    #[cfg(test)]
    after_tree_load_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    lanes: Arc<KeyedLaneMap>,
    background_tasks: Mutex<BackgroundTaskRegistry>,
    active_background_task_count: Arc<AtomicUsize>,
    search: SearchCoordinator,
    /// Latest selection sequence of each window (`None` is the primary window).
    selection_seqs: Mutex<HashMap<Option<WindowId>, u64>>,
    active_arenas: Mutex<HashMap<ArenaSessionId, ArenaRun>>,
    active_arena_count: Arc<AtomicUsize>,
    /// In-flight Quick Ask streams, at most one per window.
    active_quick_asks: Mutex<HashMap<WindowId, QuickAskRun>>,
    model_catalog: Mutex<HashMap<ProviderKind, Vec<ModelInfo>>>,
    model_catalog_by_provider: Mutex<HashMap<ProviderId, Vec<ModelInfo>>>,
    provider_cache: Mutex<ProviderClientCache>,
    http_client_pool: Arc<HttpClientPool>,
    saved_always_allow: Mutex<SavedAlwaysAllow>,
    /// What the user withdrew `Always allow` from, either one tool key or the id of
    /// an edited or deleted server, with the number of withdrawals whose turn on
    /// the preferences lane has not finished. None of these can be granted.
    pending_always_allow_revocations: Mutex<HashMap<String, usize>>,
    preferences: Mutex<AppPreferences>,
    manually_renamed_conversations: Mutex<HashSet<ConversationId>>,
    budget_alert_state: Mutex<BudgetAlertState>,
    active_cost_period: Mutex<CostPeriod>,
    cost_cache: Mutex<Option<CostSummaryCache>>,
    rss_bytes: Arc<AtomicU64>,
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
    ) -> anyhow::Result<(EngineHandle, CoreEventReceiver)> {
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
    ) -> (EngineHandle, CoreEventReceiver) {
        let (commands, cmd_rx) = CommandSender::channel();
        let (event_tx, event_rx) = core_event_channel();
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

        let state = Arc::new(EngineState {
            store,
            secrets,
            mcp: Arc::new(McpManager::with_builtin_tools(
                self::web_tools::builtin_web_tool_specs(),
            )),
            event_tx,
            event_broadcast_tx: event_broadcast_tx.clone(),
            config,
            shutdown: shutdown.clone(),
            streams: Mutex::new(StreamRegistry::new()),
            tree_cache: Mutex::new(TreeCache::new(MAX_CACHED_TREES)),
            #[cfg(test)]
            after_tree_load_hook: Mutex::new(None),
            lanes: Arc::new(KeyedLaneMap::new()),
            background_tasks: Mutex::new(BackgroundTaskRegistry::new()),
            active_background_task_count: Arc::clone(&active_background_task_count),
            search: SearchCoordinator::new(),
            selection_seqs: Mutex::new(HashMap::new()),
            active_arenas: Mutex::new(HashMap::new()),
            active_arena_count: Arc::clone(&active_arena_count),
            active_quick_asks: Mutex::new(HashMap::new()),
            model_catalog: Mutex::new(initial_model_catalog_map()),
            model_catalog_by_provider: Mutex::new(HashMap::new()),
            provider_cache: Mutex::new(ProviderClientCache::default()),
            http_client_pool: Arc::new(HttpClientPool::new()),
            saved_always_allow: Mutex::new(SavedAlwaysAllow::default()),
            pending_always_allow_revocations: Mutex::new(HashMap::new()),
            preferences: Mutex::new(AppPreferences::default()),
            manually_renamed_conversations: Mutex::new(HashSet::new()),
            budget_alert_state: Mutex::new(BudgetAlertState::default()),
            active_cost_period: Mutex::new(CostPeriod::Last30Days),
            cost_cache: Mutex::new(None),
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

        // Tell the user about panics in any background task. The `JoinError` branches
        // throughout the engine log the failed operation, but many tasks are detached.
        rt.spawn(report_panics_to_user(
            Arc::clone(&state),
            crate::diagnostics::subscribe_panic_notices(),
        ));

        // Dedicated single-flight latest-wins search worker (caps concurrent searches to 1).
        let search_state = Arc::clone(&state);
        rt.spawn(async move {
            run_search_worker(search_state).await;
        });

        // Main command loop + startup bootstrap.
        let loop_state = Arc::clone(&state);
        let refused_tx = commands.refused_tx.clone();
        let engine_loop_handle = rt.spawn(async move {
            run_engine_loop(loop_state, cmd_rx, refused_tx, startup_max_seq).await;
        });

        let handle = EngineHandle {
            commands,
            event_broadcast_tx,
            rss_bytes,
            active_arena_count,
            active_background_task_count,
            shutdown_token: shutdown,
            engine_loop_handle: Some(engine_loop_handle),
            runtime: None,
            state: Arc::downgrade(&state),
            runtime_handle: rt.clone(),
        };
        (handle, event_rx)
    }
}

async fn report_panics_to_user(
    state: Arc<EngineState>,
    mut notices: broadcast::Receiver<PanicNotice>,
) {
    loop {
        let notice = tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => break,
            received = notices.recv() => match received {
                Ok(notice) => notice,
                // Missed notices are duplicates as far as the user is concerned.
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            },
        };
        let details = notice.crash_report.map_or_else(String::new, |path| {
            format!(
                " A crash report without message text was saved to {}.",
                path.display()
            )
        });
        state.notify(
            NotificationLevel::Error,
            "Background Task Failed",
            format!(
                "An internal error stopped a background task, so its last operation may be incomplete.{details} Restart Shale if something stops responding."
            ),
        );
    }
}

impl EngineState {
    fn emit(&self, event: CoreEvent) {
        if self.event_broadcast_tx.receiver_count() > 0 {
            let _ = self.event_broadcast_tx.send(event.clone());
        }
        self.event_tx.send(event);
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

    /// Warns about images that were left out of a message. Does nothing if there are none.
    fn notify_images_not_sent(&self, omitted: &[String]) {
        if !omitted.is_empty() {
            self.notify(
                NotificationLevel::Warning,
                "Image Not Sent",
                omitted.join("\n"),
            );
        }
    }

    fn report_persistence_error(&self, context: &str, err: impl std::fmt::Display) {
        tracing::error!(context, error = %err, "SQLite persistence failed");
        self.notify(
            NotificationLevel::Error,
            "Storage Error",
            format!("{context}: {err}"),
        );
    }

    /// Starts a new selection in `window_id`, superseding only that window's earlier ones.
    fn begin_selection(&self, window_id: Option<WindowId>) -> SelectionToken {
        let mut seqs = self
            .selection_seqs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let seq = seqs.entry(window_id).or_insert(0);
        *seq += 1;
        SelectionToken {
            window_id,
            seq: *seq,
        }
    }

    fn current_selection(&self, window_id: Option<WindowId>) -> SelectionToken {
        let seqs = self
            .selection_seqs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        SelectionToken {
            window_id,
            seq: seqs.get(&window_id).copied().unwrap_or(0),
        }
    }

    fn is_current_selection(&self, selection: SelectionToken) -> bool {
        self.current_selection(selection.window_id) == selection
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

    fn mark_manually_renamed(&self, conversation_id: ConversationId) {
        if let Ok(mut set) = self.manually_renamed_conversations.lock() {
            set.insert(conversation_id);
        }
    }

    fn is_manually_renamed(&self, conversation_id: ConversationId) -> bool {
        self.manually_renamed_conversations
            .lock()
            .map(|set| set.contains(&conversation_id))
            .unwrap_or(false)
    }
}
