//! Asynchronous background engine decoupling GPUI UI views from all I/O.
//!
//! [`ShaleEngine`] owns the SQLite [`Store`], OS keychain [`SecretStore`],
//! [`McpManager`], active LLM stream [`CancellationToken`]s, and active Arena
//! sessions on a dedicated Tokio multi-thread runtime. The UI communicates
//! exclusively via [`AppCommand`] and [`CoreEvent`] channels.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use futures::StreamExt as _;
use serde_json::Value;
use shale_core::{
    AppCommand, ArenaColumn, ArenaSession, ArenaSessionId, ArenaTarget, AssistantPreset,
    Attachment, Conversation, ConversationId, ConversationTree, CoreEvent, ExportFormat,
    MAX_ARENA_COLUMNS, McpServerConfig, Message, MessageId, MessageStatus, ModelInfo, ModelParams,
    NotificationLevel, PresetId, ProviderConfig, ProviderKind, ResponseLatency, SecretKey,
    SecretStore, TokenUsage, ToolApprovalState, ToolCallOutput, ToolCallRecord,
    builtin_model_catalog, import_zed_theme_json,
};
use shale_mcp::{DEFAULT_CALL_TIMEOUT, McpManager};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, DEFAULT_COALESCE_WINDOW, ProviderError,
    build_provider, coalesce_stream, detect_local_servers,
};
use shale_store::import_chatgpt::import_chatgpt_export_with_progress;
use shale_store::{
    MemorySecretStore, Store, default_secret_store, export_conversation_json,
    export_conversation_markdown,
};
use tokio::runtime::{Builder as RuntimeBuilder, Handle as RuntimeHandle, Runtime};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::rss::sample_process_rss_bytes;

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

/// Key in `app_settings` storing the active assistant preset id.
const ACTIVE_PRESET_SETTING_KEY: &str = "ui.active_preset_id";

/// Key in `app_settings` storing user-imported Zed themes.
const IMPORTED_THEMES_SETTING_KEY: &str = "ui.imported_themes_json";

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
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            auto_detect_local: true,
            stream_persist_interval: DEFAULT_STREAM_PERSIST_INTERVAL,
            max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
            coalesce_window: DEFAULT_COALESCE_WINDOW,
            rss_poll_interval: DEFAULT_RSS_POLL_INTERVAL,
        }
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
    rss_bytes: Arc<AtomicU64>,
    active_arena_count: Arc<AtomicUsize>,
    shutdown_token: CancellationToken,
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

    /// Cancels active work and shuts down background tasks cleanly.
    pub fn shutdown(mut self) {
        self.shutdown_token.cancel();
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_secs(2));
        }
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_secs(2));
        }
    }
}

/// Serialization key for non-blocking off-loop command lanes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LaneKey {
    Conversation(ConversationId),
    Providers,
    Secrets,
    Presets,
    Mcp,
    Themes,
    Arena,
}

type BoxedTask = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Lightweight keyed FIFO task executor keeping `run_engine_loop` strictly non-blocking
/// while preserving per-conversation and per-subsystem command ordering.
struct KeyedLaneMap {
    queues: Mutex<HashMap<LaneKey, VecDeque<BoxedTask>>>,
}

impl KeyedLaneMap {
    fn new() -> Self {
        Self {
            queues: Mutex::new(HashMap::new()),
        }
    }

    fn enqueue<F>(self: &Arc<Self>, key: LaneKey, shutdown: &CancellationToken, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let task: BoxedTask = Box::pin(fut);
        let should_spawn = {
            let Ok(mut queues) = self.queues.lock() else {
                tracing::error!("command lane mutex poisoned");
                return;
            };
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
                            queues.remove(&self.key);
                            false
                        } else if queues.get(&self.key).is_some_and(|q| !q.is_empty()) {
                            true
                        } else {
                            queues.remove(&self.key);
                            false
                        }
                    };
                    if has_more && tokio::runtime::Handle::try_current().is_ok() {
                        KeyedLaneMap::spawn_worker(
                            Arc::clone(&self.lanes),
                            self.key,
                            self.shutdown.clone(),
                        );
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
                        queues.remove(&key);
                        break;
                    }
                    match queues.get_mut(&key).and_then(VecDeque::pop_front) {
                        Some(task) => Some(task),
                        None => {
                            queues.remove(&key);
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
    deleted_conversations: HashSet<ConversationId>,
    next_terminal_seq: u64,
}

impl StreamRegistry {
    fn new() -> Self {
        Self {
            active: HashMap::new(),
            last_terminal: HashMap::new(),
            deleted_conversations: HashSet::new(),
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

/// Shared internal state owned by the background Tokio engine loop.
struct EngineState {
    store: Arc<Store>,
    secrets: Arc<dyn SecretStore>,
    mcp: Arc<McpManager>,
    event_tx: mpsc::UnboundedSender<CoreEvent>,
    config: EngineConfig,
    shutdown: CancellationToken,
    streams: Mutex<StreamRegistry>,
    lanes: Arc<KeyedLaneMap>,
    search: SearchCoordinator,
    selection_seq: AtomicU64,
    active_arenas: Mutex<HashMap<ArenaSessionId, ArenaRun>>,
    active_arena_count: Arc<AtomicUsize>,
    model_catalog: Mutex<HashMap<ProviderKind, Vec<ModelInfo>>>,
    rss_bytes: Arc<AtomicU64>,
}

struct ArenaRun {
    session: ArenaSession,
    cancel: CancellationToken,
    remaining_columns: usize,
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
        let shutdown = CancellationToken::new();
        let rss_bytes = Arc::new(AtomicU64::new(sample_process_rss_bytes().unwrap_or(0)));
        let active_arena_count = Arc::new(AtomicUsize::new(0));

        let state = Arc::new(EngineState {
            store,
            secrets,
            mcp: Arc::new(McpManager::new()),
            event_tx,
            config,
            shutdown: shutdown.clone(),
            streams: Mutex::new(StreamRegistry::new()),
            lanes: Arc::new(KeyedLaneMap::new()),
            search: SearchCoordinator::new(),
            selection_seq: AtomicU64::new(0),
            active_arenas: Mutex::new(HashMap::new()),
            active_arena_count: Arc::clone(&active_arena_count),
            model_catalog: Mutex::new(initial_model_catalog_map()),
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
        rt.spawn(async move {
            run_engine_loop(loop_state, cmd_rx).await;
        });

        let handle = EngineHandle {
            cmd_tx,
            rss_bytes,
            active_arena_count,
            shutdown_token: shutdown,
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
        let _ = self.event_tx.send(event);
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

    fn cancel_all_active_arenas(&self) -> usize {
        let Ok(guard) = self.active_arenas.lock() else {
            return 0;
        };
        let mut count = 0;
        for run in guard.values() {
            if !run.cancel.is_cancelled() {
                run.cancel.cancel();
                count += 1;
            }
        }
        count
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
            let snapshot = {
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
                    let reasoning_len = active.reasoning.as_deref().map_or(0, str::len);
                    let dirty = active.content.len() != active.persisted_content_len
                        || reasoning_len != active.persisted_reasoning_len;
                    dirty.then(|| {
                        (
                            active.content.clone(),
                            active.reasoning.clone(),
                            active.content.len(),
                            reasoning_len,
                        )
                    })
                })
            };

            let Some((content_snap, reasoning_snap, content_len, reasoning_len)) = snapshot else {
                continue;
            };

            let store = Arc::clone(&self.store);
            match tokio::task::spawn_blocking(move || {
                store.update_message_content(mid, &content_snap, reasoning_snap.as_deref())
            })
            .await
            {
                Ok(Ok(())) => {
                    self.mark_stream_persisted(cid, mid, content_len, reasoning_len);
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
        if matches!(reg.active.get(&conversation_id), Some(active) if active.message_id == message_id)
        {
            reg.active.remove(&conversation_id);
        }
        if is_suppressed {
            return false;
        }
        reg.record_terminal(conversation_id, terminal_snapshot.clone());
        self.emit(event);
        true
    }

    fn cached_pricing(
        &self,
        provider: ProviderKind,
        model_id: &str,
    ) -> Option<shale_core::ModelPricing> {
        self.model_catalog.lock().ok().and_then(|map| {
            map.get(&provider)?
                .iter()
                .find(|m| m.id == model_id)
                .and_then(|m| m.pricing)
        })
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

    async fn emit_providers_updated(self: &Arc<Self>) {
        let store = Arc::clone(&self.store);
        let secrets = Arc::clone(&self.secrets);
        match tokio::task::spawn_blocking(move || {
            let providers = store.list_provider_configs()?;
            let mut configured_keys = Vec::new();
            for cfg in &providers {
                let has_keychain = secrets.has(&cfg.keychain_account).unwrap_or(false);
                let has_env = cfg
                    .kind
                    .env_var_name()
                    .and_then(|var| std::env::var(var).ok())
                    .is_some_and(|val| !val.trim().is_empty());
                if (has_keychain || has_env) && !configured_keys.contains(&cfg.kind) {
                    configured_keys.push(cfg.kind);
                }
            }
            Ok::<_, shale_store::StoreError>((providers, configured_keys))
        })
        .await
        {
            Ok(Ok((providers, configured_keys))) => {
                self.emit(CoreEvent::ProvidersUpdated {
                    providers,
                    configured_keys,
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

    async fn emit_cost_summary(self: &Arc<Self>) {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || store.compute_cost_summary()).await {
            Ok(Ok(summary)) => {
                self.emit(CoreEvent::CostSummaryUpdated { summary });
            }
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "failed to compute cost summary");
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while computing cost summary");
            }
        }
    }

    fn emit_mcp_snapshot(&self) {
        self.emit(CoreEvent::McpServersUpdated {
            servers: self.mcp.servers(),
            tools: self.mcp.tools(),
        });
    }

    /// Loads the matching [`ProviderConfig`] and its [`SecretKey`] off-thread.
    async fn resolve_provider_client(
        self: &Arc<Self>,
        provider_kind: ProviderKind,
    ) -> Result<(ProviderConfig, Arc<dyn shale_providers::LlmProvider>), String> {
        let store = Arc::clone(&self.store);
        let secrets = Arc::clone(&self.secrets);
        let (cfg, key) = tokio::task::spawn_blocking(move || {
            let configs = store.list_provider_configs()?;
            let matching: Vec<ProviderConfig> = configs
                .into_iter()
                .filter(|c| c.kind == provider_kind)
                .collect();
            let cfg = matching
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
                .cloned()
                .unwrap_or_else(|| ProviderConfig::for_kind(provider_kind));

            let mut key = secrets
                .get(&cfg.keychain_account)
                .ok()
                .flatten()
                .filter(|k| !k.is_empty());

            if key.is_none()
                && let Some(env_var) = provider_kind.env_var_name()
                && let Ok(raw) = std::env::var(env_var)
                && !raw.trim().is_empty()
            {
                key = Some(SecretKey::new(raw));
            }
            Ok::<_, shale_store::StoreError>((cfg, key))
        })
        .await
        .map_err(|e| format!("failed to load provider config: {e}"))?
        .map_err(|e| format!("failed to load provider config: {e}"))?;

        let client = build_provider(&cfg, key).map_err(|e| e.to_string())?;
        Ok((cfg, client))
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

async fn run_engine_loop(state: Arc<EngineState>, mut cmd_rx: mpsc::UnboundedReceiver<AppCommand>) {
    tokio::select! {
        biased;
        _ = state.shutdown.cancelled() => {
            shutdown_engine(&state).await;
            return;
        }
        _ = bootstrap(&state) => {}
    }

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

    shutdown_engine(&state).await;
}

async fn shutdown_engine(state: &Arc<EngineState>) {
    // Cancel all in-flight streams and shut down MCP child processes cleanly.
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
    state.mcp.cancel_all_pending("application shutting down");
    state.mcp.shutdown().await;
}

async fn bootstrap(state: &Arc<EngineState>) {
    // 1. Recover any pending/streaming rows left from a crashed prior process.
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.recover_interrupted_messages()).await {
        Ok(Ok(repaired)) if repaired > 0 => {
            tracing::info!(repaired, "marked interrupted messages as cancelled");
        }
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "failed to recover interrupted messages during bootstrap");
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking task panicked while recovering interrupted messages");
        }
    }

    // 2. Emit initial conversations (plus the first persisted tree if non-empty),
    // presets, providers, built-in model catalog, and cost summary.
    if let Some(first_conv_id) = state.emit_conversations_loaded().await {
        let store = Arc::clone(&state.store);
        match tokio::task::spawn_blocking(move || store.load_tree(first_conv_id)).await {
            Ok(Ok(tree)) => {
                state.emit(CoreEvent::ConversationLoaded {
                    tree: Box::new(tree),
                });
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    error = %err,
                    conversation_id = %first_conv_id,
                    "failed to load initial conversation tree during bootstrap"
                );
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while loading initial conversation");
            }
        }
    }
    state.emit_presets_updated().await;
    state.emit_providers_updated().await;

    let initial_models: Vec<(ProviderKind, Vec<ModelInfo>)> = state
        .model_catalog
        .lock()
        .map(|m| m.iter().map(|(&k, v)| (k, v.clone())).collect())
        .unwrap_or_default();
    for (provider, models) in initial_models {
        state.emit(CoreEvent::ModelsUpdated { provider, models });
    }

    // 3. Spawn live MCP status/tool watcher, then register and connect persisted MCP servers.
    {
        let watch_state = Arc::clone(state);
        let mut mcp_rx = watch_state.mcp.subscribe_changes();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = watch_state.shutdown.cancelled() => break,
                    res = mcp_rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                        watch_state.emit_mcp_snapshot();
                    }
                }
            }
        });
    }

    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.list_mcp_servers()).await {
        Ok(Ok(servers)) => {
            for cfg in servers {
                state.mcp.upsert_server(cfg).await;
            }
            state.emit_mcp_snapshot();

            let mcp_state = Arc::clone(state);
            tokio::spawn(async move {
                let errors = mcp_state.mcp.connect_all_enabled().await;
                for (server_id, err) in errors {
                    tracing::warn!(server_id = %server_id, error = %err, "MCP server failed to connect");
                }
                mcp_state.emit_mcp_snapshot();
            });
        }
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "failed to load MCP server configs during bootstrap");
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking task panicked while loading MCP servers");
        }
    }

    // 4. Emit persisted cost analytics.
    state.emit_cost_summary().await;

    // 5. Emit any saved imported Zed themes.
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.get_setting_json::<Vec<shale_core::ShaleThemeTokens>>(IMPORTED_THEMES_SETTING_KEY)
    })
    .await
    {
        Ok(Ok(Some(themes))) if !themes.is_empty() => {
            state.emit(CoreEvent::ThemesImported { themes });
        }
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "failed to load persisted Zed themes during bootstrap");
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking task panicked while loading persisted Zed themes");
        }
    }

    // 6. Detached concurrent local server discovery (Ollama :11434, LM Studio :1234).
    if state.config.auto_detect_local {
        let detect_state = Arc::clone(state);
        tokio::spawn(async move {
            let report = detect_local_servers().await;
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
                    provider: probe.kind,
                    models: probe.models.clone(),
                });
            }
        });
    }
}

/// Dispatches an [`AppCommand`] without ever awaiting I/O inside `run_engine_loop`.
///
/// Urgent control commands (`StopGeneration`, `ApproveToolCall`, `DenyToolCall`,
/// `SearchConversations`) complete synchronously in microseconds; all SQLite,
/// keychain, filesystem, and MCP lifecycle commands run off-loop in keyed FIFO lanes.
fn dispatch_command(state: &Arc<EngineState>, cmd: AppCommand) {
    match cmd {
        AppCommand::SendMessage {
            conversation_id,
            parent_id,
            content,
            attachments,
            provider,
            model_id,
            params,
        } => {
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_send_message(
                    &s,
                    conversation_id,
                    parent_id,
                    content,
                    attachments,
                    provider,
                    model_id,
                    params,
                )
                .await;
            });
        }
        AppCommand::EditAndBranch {
            conversation_id,
            target_message_id,
            new_content,
            attachments,
            provider,
            model_id,
            params,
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
                    provider,
                    model_id,
                    params,
                )
                .await;
            });
        }
        AppCommand::Regenerate {
            conversation_id,
            assistant_message_id,
            provider,
            model_id,
            params,
        } => {
            state.next_selection_seq();
            let s = Arc::clone(state);
            state.enqueue_conversation_task(conversation_id, async move {
                handle_regenerate(
                    &s,
                    conversation_id,
                    assistant_message_id,
                    provider,
                    model_id,
                    params,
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
        AppCommand::PromoteQuickAsk {
            prompt,
            response,
            provider,
            model_id,
        } => {
            state.next_selection_seq();
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_promote_quick_ask(&s, prompt, response, provider, model_id).await;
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
        AppCommand::RefreshModels { provider } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                match s.resolve_provider_client(provider).await {
                    Ok((_, client)) => match client.list_models().await {
                        Ok(models) => {
                            if let Ok(mut cat) = s.model_catalog.lock() {
                                cat.insert(provider, models.clone());
                            }
                            s.emit(CoreEvent::ModelsUpdated { provider, models });
                        }
                        Err(err) => {
                            s.notify(
                                NotificationLevel::Warning,
                                format!("{} Model Refresh Failed", provider.display_name()),
                                err.to_string(),
                            );
                        }
                    },
                    Err(err) => {
                        s.notify(
                            NotificationLevel::Warning,
                            format!("{} Configuration Error", provider.display_name()),
                            err,
                        );
                    }
                }
            });
        }
        AppCommand::SaveProviderConfig { config } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Providers, async move {
                handle_save_provider_config(&s, config).await;
            });
        }
        AppCommand::SaveApiKey {
            provider,
            account,
            api_key,
        } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Secrets, async move {
                handle_save_api_key(&s, provider, account, api_key).await;
            });
        }
        AppCommand::DeleteApiKey { provider, account } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Secrets, async move {
                handle_delete_api_key(&s, provider, account).await;
            });
        }
        AppCommand::ExportConversation {
            conversation_id,
            format,
            destination_path,
        } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_export_conversation(&s, conversation_id, format, destination_path).await;
            });
        }
        AppCommand::ImportChatGpt { source_path } => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_import_chatgpt(&s, source_path).await;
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
        AppCommand::SaveMcpServer { config } => {
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Mcp, async move {
                handle_save_mcp_server(&s, config).await;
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
        AppCommand::RequestCostSummary => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                s.emit_cost_summary().await;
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
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.load_tree(conversation_id)).await {
        Ok(Ok(tree)) => {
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
    let store = Arc::clone(&state.store);
    let conv_clone = conv.clone();
    match tokio::task::spawn_blocking(move || store.create_conversation(&conv_clone)).await {
        Ok(Ok(())) => {
            let tree = ConversationTree::new(conv);
            state.emit(CoreEvent::ConversationLoaded {
                tree: Box::new(tree),
            });
            state.emit_conversations_loaded().await;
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
        match store.rename_conversation(conversation_id, &title) {
            Ok(()) => {}
            Err(shale_store::StoreError::NotFound { .. }) => {
                let mut conv = Conversation::new(title);
                conv.id = conversation_id;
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
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state.emit_conversations_loaded().await;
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

    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.delete_conversation(conversation_id)).await {
        Ok(Ok(_)) => {
            state.emit(CoreEvent::ConversationDeleted { conversation_id });
            state.emit_conversations_loaded().await;
            state.emit_cost_summary().await;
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
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state.emit_conversations_loaded().await;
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

    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let mut tree = store.load_tree(conversation_id)?;
        let leaf = tree.switch_sibling(message_id, delta)?;
        store.set_active_leaf(conversation_id, Some(leaf))?;
        Ok::<_, shale_store::StoreError>(tree)
    })
    .await
    {
        Ok(Ok(tree)) => {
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

    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let mut tree = store.load_tree(conversation_id)?;
        let leaf = tree.switch_to_branch(message_id)?;
        store.set_active_leaf(conversation_id, Some(leaf))?;
        Ok::<_, shale_store::StoreError>(tree)
    })
    .await
    {
        Ok(Ok(tree)) => {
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
    let store = Arc::clone(&state.store);
    let state_for_overlay = Arc::clone(state);
    match tokio::task::spawn_blocking(move || {
        let mut tree = store.load_tree(conversation_id)?;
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
        Ok::<_, shale_store::StoreError>(forked)
    })
    .await
    {
        Ok(Ok(forked)) => {
            state.emit(CoreEvent::ConversationLoaded {
                tree: Box::new(forked),
            });
            state.emit_conversations_loaded().await;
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
        if !existing.iter().any(|c| c.id == config.id)
            && let Some(matched) = existing.iter().find(|c| c.kind == config.kind)
        {
            config.id = matched.id;
        }
        store.upsert_provider_config(&config)
    })
    .await
    {
        Ok(Ok(())) => {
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
    provider: ProviderKind,
    account: String,
    api_key: SecretKey,
) {
    let secrets = Arc::clone(&state.secrets);
    match tokio::task::spawn_blocking(move || secrets.set(&account, &api_key)).await {
        Ok(Ok(())) => {
            state.emit_providers_updated().await;
            state.notify(
                NotificationLevel::Success,
                "API Key Saved",
                format!(
                    "Stored credential for {} in secret store.",
                    provider.display_name()
                ),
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

async fn handle_delete_api_key(state: &Arc<EngineState>, provider: ProviderKind, account: String) {
    let secrets = Arc::clone(&state.secrets);
    match tokio::task::spawn_blocking(move || secrets.delete(&account)).await {
        Ok(Ok(())) => {
            state.emit_providers_updated().await;
            state.notify(
                NotificationLevel::Info,
                "API Key Removed",
                format!(
                    "Removed credential for {} from secret store.",
                    provider.display_name()
                ),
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

    if message_id.is_none() {
        state.cancel_all_active_arenas();
    }

    // Reconcile any orphaned Streaming/Pending rows in SQLite off the command loop.
    let s = Arc::clone(state);
    state.enqueue_conversation_task(conversation_id, async move {
        reconcile_orphaned_streaming_messages(&s, conversation_id, message_id).await;
    });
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

    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let mut updated = Vec::new();
        let tree = match store.load_tree(conversation_id) {
            Ok(tree) => tree,
            Err(shale_store::StoreError::NotFound { .. }) => return Ok(updated),
            Err(err) => return Err(err),
        };
        for msg in tree.all_messages() {
            let matches_target = message_id.is_none_or(|target| target == msg.id);
            if matches_target && msg.status.is_in_progress() {
                store.update_message_status(msg.id, &MessageStatus::Cancelled)?;
                updated.push((msg.id, msg.usage, msg.latency));
            }
        }
        Ok::<_, shale_store::StoreError>(updated)
    })
    .await
    {
        Ok(Ok(reconciled)) => {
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
    provider: ProviderKind,
    model_id: String,
    params: ModelParams,
) {
    state
        .cancel_and_drain_conversation_stream(
            conversation_id,
            None,
            false,
            "superseded by new message",
        )
        .await;

    let store = Arc::clone(&state.store);
    let content_clone = content.clone();
    let model_clone = model_id.clone();

    let prep = tokio::task::spawn_blocking(move || {
        let (mut tree, created_conversation) = match store.load_tree(conversation_id) {
            Ok(tree) => (tree, false),
            Err(shale_store::StoreError::NotFound { .. }) => {
                let title =
                    derive_conversation_title(&content_clone).unwrap_or_else(|| "New Chat".into());
                let mut conv = Conversation::new(title);
                conv.id = conversation_id;
                store.create_conversation(&conv)?;
                (ConversationTree::new(conv), true)
            }
            Err(err) => return Err(err),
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

        // Auto-title brand new conversations from the first user prompt.
        let mut conversations_changed = created_conversation;
        let existing_title = tree.conversation().title.trim();
        if (existing_title.is_empty() || existing_title.eq_ignore_ascii_case("new chat"))
            && let Some(derived) = derive_conversation_title(&user_msg.content)
        {
            tree.conversation_mut().title = derived.clone();
            store.rename_conversation(conversation_id, &derived)?;
            conversations_changed = true;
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
            tree.conversation().clone(),
            user_msg,
            assistant_msg,
            history,
            conversations_changed,
        ))
    })
    .await;

    let (conv, user_msg, assistant_msg, history, conversations_changed) = match prep {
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

    state.clear_conversation_deleted(conversation_id);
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
        provider,
        model_id,
        params,
    );

    if conversations_changed {
        state.emit_conversations_loaded().await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_edit_and_branch(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    target_message_id: MessageId,
    new_content: String,
    attachments: Vec<Attachment>,
    provider: ProviderKind,
    model_id: String,
    params: ModelParams,
) {
    state
        .cancel_and_drain_conversation_stream(
            conversation_id,
            None,
            false,
            "superseded by edit and branch",
        )
        .await;

    let store = Arc::clone(&state.store);
    let model_clone = model_id.clone();

    let prep = tokio::task::spawn_blocking(move || {
        let mut tree = store.load_tree(conversation_id)?;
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
        provider,
        model_id,
        params,
    );
}

async fn handle_regenerate(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    assistant_message_id: MessageId,
    provider: ProviderKind,
    model_id: String,
    params: ModelParams,
) {
    state
        .cancel_and_drain_conversation_stream(
            conversation_id,
            None,
            false,
            "superseded by regenerate",
        )
        .await;

    let store = Arc::clone(&state.store);
    let model_clone = model_id.clone();

    let prep = tokio::task::spawn_blocking(move || {
        let mut tree = store.load_tree(conversation_id)?;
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
        provider,
        model_id,
        params,
    );
}

fn spawn_assistant_stream(
    state: Arc<EngineState>,
    conversation_id: ConversationId,
    mut assistant_msg: Message,
    mut history: Vec<Message>,
    provider_kind: ProviderKind,
    model_id: String,
    params: ModelParams,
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

        let client = match state.resolve_provider_client(provider_kind).await {
            Ok((_, c)) => c,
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

        let mut replay_state: HashMap<String, Value> = HashMap::new();
        let mut last_persist = Instant::now();
        let max_rounds = state.config.max_tool_rounds.max(1);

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

            let tools = state.mcp.tools();
            let chat_req = ChatRequest::new(model_id.clone(), history.clone(), params.clone())
                .with_tools(tools)
                .with_replay_state(replay_state.clone());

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
                .with_pricing(state.cached_pricing(provider_kind, &model_id))
                .with_started_at(round_started);
            let mut stream = coalesce_stream(part_stream, coalesce_cfg);

            let mut round_text = String::new();
            let mut round_reasoning = String::new();
            let mut pending_calls: Vec<(String, String, Value, Option<Value>)> = Vec::new();
            let mut round_usage: Option<TokenUsage> = None;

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
                            {
                                let store = Arc::clone(&state.store);
                                let mid = message_id;
                                let content_snap = assistant_msg.content.clone();
                                let reasoning_snap = assistant_msg.reasoning.clone();
                                let content_len = content_snap.len();
                                let reasoning_len = reasoning_snap.as_deref().map_or(0, str::len);
                                match tokio::task::spawn_blocking(move || {
                                    store.update_message_content(
                                        mid,
                                        &content_snap,
                                        reasoning_snap.as_deref(),
                                    )
                                })
                                .await
                                {
                                    Ok(Ok(())) => {
                                        state.mark_stream_persisted(
                                            conversation_id,
                                            message_id,
                                            content_len,
                                            reasoning_len,
                                        );
                                    }
                                    Ok(Err(shale_store::StoreError::NotFound { .. }))
                                        if suppress_events.load(Ordering::SeqCst)
                                            || state.is_conversation_deleted(conversation_id) => {}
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

            // If no tool calls were requested, or we hit the round cap, finish the turn!
            if pending_calls.is_empty() || round + 1 >= max_rounds {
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
                    state.emit_cost_summary().await;
                    state.emit_conversations_loaded().await;
                }
                return;
            }

            // Execute requested MCP tool calls behind explicit Pending -> Approved/Denied gate.
            let mut round_records: Vec<ToolCallRecord> = Vec::with_capacity(pending_calls.len());
            for (provider_call_id, wire_name, arguments, _provider_state) in pending_calls {
                if cancel.is_cancelled() {
                    break;
                }

                let Some(tool_ref) = chat_req.resolve_tool(&wire_name) else {
                    let mut failed =
                        ToolCallRecord::pending("unknown", wire_name.clone(), arguments);
                    failed.provider_call_id = Some(provider_call_id);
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

                match state
                    .mcp
                    .request_approval_for_conversation(conversation_id, record.clone())
                {
                    Ok(tc_id) => {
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
                        state.record_tool_call_and_emit(conversation_id, message_id, record, true);

                        let completed = tokio::select! {
                            _ = cancel.cancelled() => {
                                let _ = state.mcp.deny(tc_id, "generation stopped");
                                let mut cancelled_rec = assistant_msg.tool_calls[idx].clone();
                                cancelled_rec.approval = ToolApprovalState::Denied {
                                    reason: "generation stopped".into(),
                                };
                                cancelled_rec.output = Some(ToolCallOutput {
                                    content: "Generation stopped by user.".into(),
                                    is_error: true,
                                    structured_content: None,
                                });
                                cancelled_rec.finished_at = Some(Utc::now());
                                cancelled_rec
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
        Ok(Ok(())) => {}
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

    let total_ms = started.elapsed().as_millis() as u64;
    let latency = ResponseLatency::from_metrics(
        first_token_ms.unwrap_or(total_ms),
        total_ms,
        usage.map_or(0, |u| u.output_tokens),
    );
    assistant_msg.status = MessageStatus::Cancelled;
    assistant_msg.usage = usage;
    assistant_msg.latency = Some(latency);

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
            usage,
            latency: Some(latency),
            status: MessageStatus::Cancelled,
        },
    );
    if emitted {
        state.emit_cost_summary().await;
    }
}

async fn persist_and_emit_stream_error(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    error: String,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) {
    let conversation_id = assistant_msg.conversation_id;
    let message_id = assistant_msg.id;
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        return;
    }

    assistant_msg.status = MessageStatus::Error(error.clone());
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
    );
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

    let client = match state.resolve_provider_client(target.provider_kind).await {
        Ok((_, c)) => c,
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
    let req = ChatRequest::new(target.model_id.clone(), vec![user_msg], target.params);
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
        .with_pricing(state.cached_pricing(target.provider_kind, &target.model_id))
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
    let snapshot = {
        state.active_arenas.lock().ok().and_then(|mut arenas| {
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
            }
            state.sync_active_arena_count(arenas.len());
            snap
        })
    };
    guard.finished = true;

    if let Some(sess) = snapshot {
        let store = Arc::clone(&state.store);
        match tokio::task::spawn_blocking(move || store.save_arena_session(&sess)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                state.report_persistence_error("Failed to persist Arena session", err);
            }
            Err(err) => {
                state.report_persistence_error("Arena session persistence task failed", err);
            }
        }
    }

    state.emit(CoreEvent::ArenaColumnFinished {
        session_id,
        column_index,
        usage,
        latency,
        cost_usd,
        status,
    });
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

async fn handle_promote_quick_ask(
    state: &Arc<EngineState>,
    prompt: String,
    response: String,
    provider: ProviderKind,
    model_id: String,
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
                            if params.system_prompt.is_none() && !p.system_prompt.trim().is_empty()
                            {
                                params.system_prompt = Some(p.system_prompt);
                            }
                            params
                        })
                })
                .unwrap_or_default();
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
            tree.insert_message(Message::assistant(
                conv_id,
                Some(u_id),
                provider,
                model_clone,
                response,
                MessageStatus::Complete,
            ))?;
            None
        };

        store.save_tree(&tree)?;
        Ok::<_, shale_store::StoreError>((tree, stream_payload))
    })
    .await;

    match res {
        Ok(Ok((tree, stream_payload))) => {
            state.emit(CoreEvent::ConversationLoaded {
                tree: Box::new(tree),
            });
            state.emit_conversations_loaded().await;
            if let Some((conv_id, assistant_msg, history, params)) = stream_payload {
                spawn_assistant_stream(
                    Arc::clone(state),
                    conv_id,
                    assistant_msg,
                    history,
                    provider,
                    model_id,
                    params,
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

async fn handle_export_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    format: ExportFormat,
    destination_path: String,
) {
    let store = Arc::clone(&state.store);
    let state_for_overlay = Arc::clone(state);
    let dest = PathBuf::from(&destination_path);
    let res = tokio::task::spawn_blocking(move || {
        let mut tree = store.load_tree(conversation_id)?;
        state_for_overlay.overlay_live_stream_onto_tree(conversation_id, &mut tree);
        let payload = match format {
            ExportFormat::Markdown => export_conversation_markdown(&tree),
            ExportFormat::Json => export_conversation_json(&tree)?,
        };
        if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest, payload)?;
        Ok::<_, shale_store::StoreError>(())
    })
    .await;

    match res {
        Ok(Ok(())) => {
            state.notify(
                NotificationLevel::Success,
                "Export Complete",
                format!("Exported conversation to {destination_path}"),
            );
        }
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Export Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "export task panicked"),
    }
}

async fn handle_import_chatgpt(state: &Arc<EngineState>, source_path: String) {
    let store = Arc::clone(&state.store);
    let event_tx = state.event_tx.clone();
    let path = PathBuf::from(&source_path);
    let mut last_reported = 0u64;

    let res = tokio::task::spawn_blocking(move || {
        import_chatgpt_export_with_progress(&store, &path, |report| {
            if report.imported_conversations >= last_reported + 25 {
                last_reported = report.imported_conversations;
                let _ = event_tx.send(CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Importing ChatGPT Export".into(),
                    message: report.summary(),
                });
            }
        })
    })
    .await;

    match res {
        Ok(Ok(report)) => {
            state.emit_conversations_loaded().await;
            state.emit_cost_summary().await;
            state.notify(
                NotificationLevel::Success,
                "ChatGPT Import Complete",
                report.summary(),
            );
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "ChatGPT Import Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "import_chatgpt task panicked"),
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

async fn handle_save_mcp_server(state: &Arc<EngineState>, config: McpServerConfig) {
    let store = Arc::clone(&state.store);
    let cfg_for_store = config.clone();
    match tokio::task::spawn_blocking(move || store.upsert_mcp_server(&cfg_for_store)).await {
        Ok(Ok(())) => {
            let server_id = config.id.clone();
            let should_connect = config.enabled;
            state.mcp.upsert_server(config).await;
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
    let first = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut chars = first.chars();
    let head: String = chars.by_ref().take(60).collect();
    if chars.next().is_some() {
        Some(format!("{head}..."))
    } else {
        Some(head)
    }
}
