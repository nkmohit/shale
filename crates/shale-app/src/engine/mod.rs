//! Asynchronous background engine decoupling GPUI UI views from all I/O.
//!
//! [`ShaleEngine`] owns the SQLite [`Store`], OS keychain [`SecretStore`],
//! [`McpManager`], active LLM stream [`CancellationToken`]s, and active Arena
//! sessions on a dedicated Tokio multi-thread runtime. The UI communicates
//! exclusively via [`AppCommand`] and [`CoreEvent`] channels.

mod arena;
mod arena_history;
mod artifact_preview;
mod assistant_stream;
mod attachments;
mod bootstrap;
mod chat_restore;
mod compaction;
mod conversations;
mod costs;
mod database_backup;
mod diagnostics;
mod dispatch;
mod drafts;
mod folder_setup;
mod foreign_image;
mod image_metadata;
mod images;
mod import_export;
mod knowledge;
mod knowledge_open;
mod library;
mod local_models;
mod local_runtime;
mod mcp;
mod mcp_context;
mod models;
mod notices;
mod open_target;
mod preferences;
mod providers;
mod quick_ask;
mod ratings;
mod request_snapshots;
mod request_tokens;
mod resume;
mod scheduler;
mod secret_upgrade;
mod settings;
mod stream_recovery;
mod streaming;
mod sync;
mod system_codec;
mod terminal_snapshots;
mod themes;
mod titles;
mod tool_scope;
mod tree_cache;
mod turn_meter;
mod turns;
mod unsaved_replies;
mod utility_completion;
mod voice;
mod web_tools;

#[cfg(test)]
mod lost_results_tests;
#[cfg(test)]
mod memory_bounds_tests;
#[cfg(test)]
mod panic_tests;
#[cfg(test)]
mod tests;

pub use self::knowledge_open::{KnowledgeSourceAction, KnowledgeSourceOpener};
pub use self::mcp::BrowserOpener;
pub use chat_restore::ChatRestoreMark;
pub use diagnostics::EngineRegistrySnapshot;
pub use mcp::{clear_pause_after_tool_persist, pause_after_tool_persist};
pub use preferences::save_preference_changes_after_shutdown;
pub use settings::{
    persisted_quick_ask_shortcut, persisted_restore_last_conversation,
    persisted_startup_preferences,
};

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use shale_core::{
    AppCommand, AppPreferences, ArenaSessionId, AttachmentId, ConversationId, CoreEvent,
    CostPeriod, DiscoveredRuntimeSummary, McpOAuthIndexStore, MessageId, ModelInfo, ModelParams,
    Notice, NotificationLevel, ProviderId, ProviderKind, SecretStore, ToolRefusal, WindowId,
};
use shale_mcp::{McpManager, OAuthOptions, ToolOutputBudget};
use shale_providers::{DEFAULT_COALESCE_WINDOW, HttpClientPool, LocalRuntimeTarget};
use shale_store::{MemorySecretStore, Store, default_secret_store};
use tokio::runtime::{Builder as RuntimeBuilder, Handle as RuntimeHandle, Runtime};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::diagnostics::PanicNotice;
use crate::event_channel::{CoreEventReceiver, CoreEventSender, core_event_channel};
use crate::hotkey::HotkeyRequestSender;
use crate::rss::sample_process_rss_bytes;
use crate::rss_sampler::{
    RssSnapshot, RssTelemetryControl, rss_telemetry_channel, run_rss_sampler,
};
use crate::single_instance::InstanceLock;
use crate::system_activity::RunningWork;
use crate::voice::{AudioBackend, native_audio_backend};

use self::arena::ArenaRun;
use self::bootstrap::run_engine_loop;
use self::compaction::CompactionRegistry;
use self::costs::{BudgetAlertState, CostSummaryCache};
use self::drafts::DraftBook;
use self::images::SmallerImage;
use self::knowledge::KnowledgeIndexJobs;
use self::local_runtime::LocalContexts;
use self::mcp::SavedAlwaysAllow;
use self::models::initial_model_catalog_map;
use self::providers::{KeySaves, ProviderClientCache};
use self::quick_ask::QuickAskRun;
use self::scheduler::{
    BackgroundTaskRegistry, KeyedLaneMap, LaneKey, SearchCoordinator, run_search_worker,
};
use self::streaming::StreamRegistry;
use self::tree_cache::TreeCache;
use self::voice::VoiceRuns;

/// Capacity of the multi-window [`CoreEvent`] broadcast fan-out channel.
const EVENT_BROADCAST_CAPACITY: usize = 2048;

/// Sends every [`CoreEvent`] to all windows after the first one.
///
/// The channel reserves room for [`EVENT_BROADCAST_CAPACITY`] events when it is
/// created. Most sessions never open a second window, so it is created by the first
/// [`Self::subscribe`] call. Clones share the channel.
#[derive(Clone, Default)]
pub struct LazyEventBroadcaster {
    sender: Arc<OnceLock<broadcast::Sender<CoreEvent>>>,
}

impl From<broadcast::Sender<CoreEvent>> for LazyEventBroadcaster {
    /// Uses an existing channel, for example a small one in a test.
    fn from(sender: broadcast::Sender<CoreEvent>) -> Self {
        Self {
            sender: Arc::new(OnceLock::from(sender)),
        }
    }
}

impl LazyEventBroadcaster {
    /// Returns a receiver for all events sent from now on.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<CoreEvent> {
        self.sender
            .get_or_init(|| broadcast::Sender::new(EVENT_BROADCAST_CAPACITY))
            .subscribe()
    }

    /// Whether the channel exists, that is, whether anything ever subscribed.
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.sender.get().is_some()
    }

    fn send(&self, event: &CoreEvent) {
        if let Some(sender) = self.sender.get()
            && sender.receiver_count() > 0
        {
            // The last window can close between the check and this line.
            let _ = sender.send(event.clone());
        }
    }
}

/// Commands that can wait for the engine loop. The loop only hands commands on, so
/// more than a few wait only if the engine gets no processor time at all.
const COMMAND_CAPACITY: usize = 1024;

/// Slots of [`COMMAND_CAPACITY`] that only [urgent](is_urgent) commands may use.
const COMMAND_SLOTS_FOR_URGENT: usize = 64;

/// Notices that can wait for the UI thread. Half of the slots are kept for warnings and errors.
const NOTICE_CAPACITY: usize = 256;

/// Default interval between intermediate SQLite checkpoints while streaming.
pub const DEFAULT_STREAM_PERSIST_INTERVAL: Duration = Duration::from_millis(500);

/// How long the vectors of a knowledge folder stay in memory after the last search.
const KNOWLEDGE_VECTOR_IDLE_TIME: Duration = Duration::from_mins(10);

/// How often idle vectors are looked for while there are any in memory.
const KNOWLEDGE_VECTOR_RELEASE_INTERVAL: Duration = Duration::from_mins(1);

/// Default maximum number of consecutive MCP tool-calling rounds per turn.
pub const DEFAULT_MAX_TOOL_ROUNDS: usize = shale_core::DEFAULT_MAX_TOOL_ROUNDS as usize;

/// Default interval for process RSS sampling while a focused window shows it.
pub const DEFAULT_RSS_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Default interval between automatic runs while multi-device sync is on.
pub const DEFAULT_SYNC_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Bounded timeout when draining a superseded or cancelled stream before mutating SQLite.
const STREAM_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum number of recently finished stream snapshots retained for load-tree overlay.
pub const MAX_TERMINAL_SNAPSHOTS: usize = 64;

/// Byte budget of those snapshots. Tool output makes a single reply several MiB large.
/// The newest snapshot is kept even if it exceeds the budget alone.
const MAX_TERMINAL_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;

/// How long a finished stream snapshot is kept. A tree read that began before the reply
/// was saved needs it, and such a read takes far less time than this.
const TERMINAL_SNAPSHOT_TTL: Duration = Duration::from_secs(60);

/// Maximum number of conversation trees retained in the in-memory LRU cache.
pub const MAX_CACHED_TREES: usize = 8;

/// Maximum estimated heap byte budget across cached conversation trees.
///
/// Small/medium conversations retain up to [`MAX_CACHED_TREES`] entries for instant
/// re-selection, while large multi-hundred-message or 10k-message conversations evict
/// cold trees promptly instead of pinning tens or hundreds of MiB alongside `active_tree`.
/// Trees that are shown or still being written stay regardless.
const MAX_CACHED_TREE_BYTES: usize = 8 * 1024 * 1024;

/// Key in `app_settings` storing the active assistant preset id.
const ACTIVE_PRESET_SETTING_KEY: &str = "ui.active_preset_id";

/// Key in `app_settings` storing user-imported Zed themes.
const IMPORTED_THEMES_SETTING_KEY: &str = "ui.imported_themes_json";

/// Prefix of the keys in `app_settings` storing which models of a provider accept images.
/// The provider id follows.
const MODEL_VISION_SETTING_PREFIX: &str = "models.vision.v1.";

/// Key in `app_settings` recording that the user closed the notice that knowledge
/// excerpts are sent to a provider outside this device.
const KNOWLEDGE_DISCLOSURE_SETTING_KEY: &str = "knowledge.remote_disclosure_acknowledged.v1";

/// Maximum number of knowledge passages retrieved per RAG-enabled turn.
const DEFAULT_KNOWLEDGE_TOP_K: usize = 6;

/// Maximum character budget for formatted local knowledge citations injected into system context.
///
/// The context gauge reserves room for the same amount. The store places the closest neural
/// match by this size: lower `PROMPT_PASSAGE_CHARS` in `shale-store` too if this gets smaller.
const DEFAULT_KNOWLEDGE_CONTEXT_CHARS: usize = shale_core::MAX_KNOWLEDGE_CONTEXT_CHARS;

/// Shown when a tool call is cut off by the output token limit and is not run.
const TRUNCATED_TOOL_CALL_REASON: &str = "The model output was cut off by the token limit before the tool call finished. The tool was not executed.";

/// Shown when tool arguments are not a JSON object and the call is not run.
const INVALID_TOOL_ARGUMENTS_REASON: &str =
    "Tool call arguments were incomplete or not a JSON object. The tool was not executed.";

/// Reason shown when a task that reads stored data panicked.
const INTERNAL_ERROR: &str = "an internal error occurred";

/// Shown on a response whose streaming task panicked.
const STREAM_PANIC_ERROR: &str =
    "An internal error interrupted this response. The text received so far was kept.";

/// Shown when a content filter aborted the turn before tool calls can be trusted.
const FILTERED_TOOL_CALL_REASON: &str =
    "The model output was stopped by a content filter. The tool was not executed.";

/// Per-probe timeout for concurrent local runtime discovery.
const DEFAULT_LOCAL_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(1_200);

/// Chat that the engine loads at startup, unless another one was selected first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InitialConversation {
    /// The first chat in the sidebar.
    #[default]
    First,
    /// The chat that was open last, if it still exists.
    Saved(ConversationId),
    /// None, so that the window shows an empty new chat.
    NewChat,
}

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
    /// Interval for sampling process RSS off the UI thread while a focused window shows it.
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
    /// Chat to load at startup. Quick Ask mode loads none.
    pub initial_conversation: InitialConversation,
    /// Set in the store before the startup chat is loaded. Whoever shows the chat
    /// clears it. `None` when nobody does (headless or tests).
    pub chat_restore_mark: Option<Arc<ChatRestoreMark>>,
    /// Optional explicit byte budget for tool outputs sent back to the model.
    /// When `None`, derived from the active model's context window (falling back
    /// to [`ToolOutputBudget::default`]).
    pub tool_output_budget: Option<ToolOutputBudget>,
    /// Opens OAuth authorization pages for MCP sign-in. Tests replace the
    /// system browser with a local client.
    pub browser_opener: BrowserOpener,
    /// Opens or reveals cited local knowledge files. Tests replace the editor
    /// and OS launcher with a recorder.
    pub knowledge_source_opener: KnowledgeSourceOpener,
    /// Proof that this process owns the database file. When `None`, the engine
    /// tries to take the lock itself. Crash recovery is skipped without it.
    pub instance_lock: Option<Arc<InstanceLock>>,
    /// Interval between automatic sync runs. Only used while sync is on.
    pub sync_interval: Duration,
    /// Optional base URL replacing the selected web search backend's endpoint
    /// (used in tests against local loopback mock servers).
    pub web_search_endpoint_override: Option<String>,
    /// Treats every endpoint as able to run provider-native web search (used in
    /// tests against local loopback mock servers).
    pub force_native_web_search_support: bool,
    /// Optional audio device override (used in tests so nothing records or plays).
    /// When `None`, the platform backend is used.
    pub audio_backend: Option<Arc<dyn AudioBackend>>,
    /// Whether Shale runs inside the Flatpak sandbox. Only files that the user chose in a
    /// file dialog reach the host there. Any other path may be a temporary folder that
    /// disappears when Shale quits.
    pub flatpak_sandbox: bool,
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
            initial_conversation: InitialConversation::First,
            chat_restore_mark: None,
            tool_output_budget: None,
            browser_opener: BrowserOpener::default(),
            knowledge_source_opener: KnowledgeSourceOpener::default(),
            instance_lock: None,
            sync_interval: DEFAULT_SYNC_INTERVAL,
            web_search_endpoint_override: None,
            force_native_web_search_support: false,
            audio_backend: None,
            // Flatpak puts this file into every sandbox.
            flatpak_sandbox: cfg!(target_os = "linux") && Path::new("/.flatpak-info").exists(),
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

    /// Replaces the platform microphone, speaker and speech engine.
    #[must_use]
    pub fn with_audio_backend(mut self, backend: Arc<dyn AudioBackend>) -> Self {
        self.audio_backend = Some(backend);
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
#[derive(Debug, Clone)]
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

/// Monotonic generation tracker for background citation checks. A global sequence
/// prevents ABA collisions if an entry is forgotten when a conversation is deleted.
#[derive(Debug, Default)]
struct CitationCheckSeqs {
    next: u64,
    by_conversation: HashMap<ConversationId, u64>,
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
            | AppCommand::StopArenaColumn { .. }
            | AppCommand::RespondToElicitation { .. }
            | AppCommand::StopDictation { .. }
            | AppCommand::CancelDictation { .. }
            | AppCommand::StopReadAloud { .. }
            | AppCommand::CancelQuickAsk { .. }
            | AppCommand::CancelUpdateDownload
            | AppCommand::SyncWindowState
            | AppCommand::SelectConversation { .. }
            | AppCommand::RevealMessage { .. }
            | AppCommand::CreateConversation { .. }
            // These carry text that exists nowhere else.
            | AppCommand::StartConversation { .. }
            | AppCommand::SendMessage { .. }
            | AppCommand::EditAndBranch { .. }
            | AppCommand::PromoteQuickAsk { .. }
            | AppCommand::SaveComposerDraft { .. }
            | AppCommand::AddDraftAttachment { .. }
    )
}

/// Counts the commands that a full queue refused, so that windows can repair what they
/// already show as done.
#[derive(Debug, Default)]
pub struct RefusedCommands {
    total: u64,
    /// Request ids of refused new conversations that no window has heard about yet.
    creations: Vec<u64>,
    /// Refused messages, edits, Quick Ask answers, presets, folder settings and ratings.
    /// Their text exists nowhere else, so it is given back. Also transfers of the library,
    /// whose card waits for an answer.
    texts: Vec<WindowCommand>,
}

impl RefusedCommands {
    /// Number of commands refused so far.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.total
    }

    fn record(&mut self, command: &WindowCommand) {
        self.total += 1;
        match &command.command {
            AppCommand::CreateConversation {
                request_id: Some(request_id),
                ..
            }
            | AppCommand::StartConversation {
                request_id: Some(request_id),
                ..
            } => self.creations.push(*request_id),
            AppCommand::SendMessage { .. }
            | AppCommand::EditAndBranch { .. }
            | AppCommand::PromoteQuickAsk { .. }
            | AppCommand::SavePreset { .. }
            | AppCommand::SaveFolderSetup { .. }
            | AppCommand::RateReply { .. }
            | AppCommand::ExportLibrary { .. }
            | AppCommand::PreviewLibraryImport { .. }
            | AppCommand::ImportLibrary { .. } => self.texts.push(command.clone()),
            _ => {}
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

/// Takes the instance lock for a file-backed `store` when the caller did not
/// pass one in. In-memory stores are private to the process and need none.
fn acquire_instance_lock(store: &Store) -> Option<Arc<InstanceLock>> {
    match InstanceLock::try_acquire(store.path()?) {
        Ok(Some(lock)) => Some(Arc::new(lock)),
        Ok(None) => {
            tracing::warn!("another instance owns this database; skipping crash recovery");
            None
        }
        Err(err) => {
            tracing::warn!(error = %err, "cannot lock this database; skipping crash recovery");
            None
        }
    }
}

/// Handle held by the UI (or tests) to dispatch [`AppCommand`]s to [`ShaleEngine`].
pub struct EngineHandle {
    commands: CommandSender,
    event_broadcaster: LazyEventBroadcaster,
    notice_rx: Option<mpsc::Receiver<Notice>>,
    rss_bytes: Arc<AtomicU64>,
    rss_control: RssTelemetryControl,
    rss_update_tx: watch::Sender<RssSnapshot>,
    active_arena_count: Arc<AtomicUsize>,
    active_background_task_count: Arc<AtomicUsize>,
    running_work: RunningWork,
    shutdown_token: CancellationToken,
    /// Weak so that holding a handle never keeps a stopped engine's state alive.
    state: Weak<EngineState>,
    runtime_handle: RuntimeHandle,
    engine_loop_handle: Option<tokio::task::JoinHandle<()>>,
    runtime: Option<Runtime>,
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
        self.event_broadcaster.subscribe()
    }

    /// Clones the [`CoreEvent`] broadcaster so multi-window coordinators can
    /// subscribe newly spawned windows dynamically.
    #[must_use]
    pub fn event_broadcaster(&self) -> LazyEventBroadcaster {
        self.event_broadcaster.clone()
    }

    /// Takes the receiver of every [`Notice`] since the engine started. The app reads it
    /// once for all windows; later calls return `None`.
    pub fn take_notices(&mut self) -> Option<mpsc::Receiver<Notice>> {
        self.notice_rx.take()
    }

    /// Returns a shared atomic holding the latest sampled process RSS in bytes.
    #[must_use]
    pub fn rss_bytes_atomic(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.rss_bytes)
    }

    /// Returns the control handle that pauses and resumes background RSS sampling.
    #[must_use]
    pub fn rss_telemetry_control(&self) -> RssTelemetryControl {
        self.rss_control.clone()
    }

    /// Subscribes to [`RssSnapshot`]s from the engine's RSS sampler. Nothing is sent while
    /// sampling is paused or RSS stays steady.
    #[must_use]
    pub fn subscribe_rss(&self) -> watch::Receiver<RssSnapshot> {
        self.rss_update_tx.subscribe()
    }

    /// Returns whether background RSS sampling is currently active.
    #[must_use]
    pub fn is_rss_polling_active(&self) -> bool {
        self.rss_control.is_active()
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

    /// Tells whether replies, Arena columns, tool calls or other model requests are running.
    #[must_use]
    pub fn running_work(&self) -> &RunningWork {
        &self.running_work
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
    event_broadcaster: LazyEventBroadcaster,
    notice_tx: mpsc::Sender<Notice>,
    config: EngineConfig,
    shutdown: CancellationToken,
    drafts: DraftBook,
    /// Lock order invariant: whenever both `streams` and `tree_cache` are acquired,
    /// always lock `streams` before `tree_cache`.
    streams: Mutex<StreamRegistry>,
    tree_cache: Mutex<TreeCache>,
    /// Runs once, right after the next tree is read from SQLite and before the caller can
    /// cache it, so tests can place a stream's finish exactly inside that window.
    #[cfg(test)]
    after_tree_load_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    lanes: Arc<KeyedLaneMap>,
    compactions: Mutex<CompactionRegistry>,
    background_tasks: Mutex<BackgroundTaskRegistry>,
    active_background_task_count: Arc<AtomicUsize>,
    preview_files: Arc<artifact_preview::ArtifactPreviewFiles>,
    /// Queued and running knowledge index jobs, so each can be cancelled.
    knowledge_index_jobs: Mutex<KnowledgeIndexJobs>,
    /// Held while the folder list is read and emitted. The two knowledge lanes
    /// run concurrently, and without it an older list could be emitted last.
    knowledge_folders_emit: tokio::sync::Mutex<()>,
    /// Held while reading and emitting `DatabaseMaintenanceStatusUpdated` and
    /// terminal maintenance completion events so a concurrent status refresh
    /// cannot deliver a stale snapshot or stale `*_in_progress = true` last.
    database_maintenance_emit: tokio::sync::Mutex<()>,
    search: SearchCoordinator,
    /// Latest selection sequence of each window (`None` is the primary window).
    selection_seqs: Mutex<HashMap<Option<WindowId>, u64>>,
    /// Latest citation check generation per conversation, so a slow older check
    /// cannot emit stale file status after a newer check.
    citation_check_seqs: Mutex<CitationCheckSeqs>,
    active_arenas: Mutex<HashMap<ArenaSessionId, ArenaRun>>,
    active_arena_count: Arc<AtomicUsize>,
    /// In-flight Quick Ask streams, at most one per window.
    active_quick_asks: Mutex<HashMap<WindowId, QuickAskRun>>,
    audio: Arc<dyn AudioBackend>,
    voice_runs: Mutex<VoiceRuns>,
    model_catalog: Mutex<HashMap<ProviderKind, Vec<ModelInfo>>>,
    model_catalog_by_provider: Mutex<HashMap<ProviderId, Vec<ModelInfo>>>,
    /// Models whose server refused tools, whatever the catalogs say. Forgotten when the models
    /// are listed again or the server changes.
    tool_refusals: Mutex<HashSet<ToolRefusal>>,
    local_contexts: Mutex<LocalContexts>,
    /// Result of the last scan for local servers, for windows that open later.
    last_runtime_scan: Mutex<Option<Vec<DiscoveredRuntimeSummary>>>,
    provider_cache: Mutex<ProviderClientCache>,
    /// Active provider and web-search secrets observed in-session for exact-value snapshot scrubbing.
    known_snapshot_secrets: Mutex<request_snapshots::KnownSnapshotSecrets>,
    /// Keychain accounts for which a `SaveApiKey` command is not finished yet.
    key_saves: Arc<KeySaves>,
    /// Whether the last `ProvidersUpdated` listed keys that are held in memory only.
    session_only_keys_shown: AtomicBool,
    /// The same for the last `WebSearchKeysUpdated`.
    session_only_web_search_keys_shown: AtomicBool,
    http_client_pool: Arc<HttpClientPool>,
    local_model_pulls: Mutex<local_models::LocalModelPulls>,
    saved_always_allow: Mutex<SavedAlwaysAllow>,
    /// What the user withdrew `Always allow` from, either one tool key or the id of
    /// an edited or deleted server, with the number of withdrawals whose turn on
    /// the preferences lane has not finished. None of these can be granted.
    pending_always_allow_revocations: Mutex<HashMap<String, usize>>,
    /// Sizes read from image headers, `None` when a header could not be read, with the length
    /// of the data they were read from. An edited message can keep the id of a shrunk image.
    image_sizes: Mutex<HashMap<shale_core::AttachmentId, (usize, Option<shale_core::ImageSize>)>>,
    preferences: Mutex<AppPreferences>,
    /// Set once the stored preferences were read. Until then the caches above hold defaults
    /// and no window can know the stored values, so nothing may replace the stored blob.
    preferences_loaded: AtomicBool,
    manually_renamed_conversations: Mutex<HashSet<ConversationId>>,
    /// Requested message deletions that have not been answered yet. Events about them are
    /// emitted while this is locked, so a repeated announcement cannot follow the answer.
    pending_message_deletions: Mutex<HashSet<(ConversationId, MessageId)>>,
    /// Messages deleted since the start. An Arena run on screen can still hold their text and
    /// must not add it again. No run can be reopened after a restart, so memory is enough.
    deleted_messages: Mutex<HashSet<MessageId>>,
    /// Images that the user was told are left out because of a request limit. Later turns
    /// leave them out again, which is no news.
    reported_omitted_images: Mutex<HashSet<(AttachmentId, ProviderKind)>>,
    /// Images of earlier messages that the user was told are made smaller for a provider.
    reported_smaller_images: Mutex<HashSet<SmallerImage>>,
    /// The last warning that semantic retrieval fell back to keyword search.
    reported_semantic_fallback: Mutex<Option<String>>,
    budget_alert_state: Mutex<BudgetAlertState>,
    active_cost_period: Mutex<CostPeriod>,
    rating_queue: self::ratings::RatingQueue,
    cost_cache: Mutex<Option<CostSummaryCache>>,
    /// Set once a failing cost summary was reported, until one succeeds again.
    cost_failure_notified: AtomicBool,
    /// Set once `CoreEvent::SchemaChangedUnderneath` has been emitted.
    schema_changed_emitted: AtomicBool,
    /// Held while reading and emitting the knowledge override snapshot so
    /// concurrent conversation lanes cannot deliver an older snapshot last.
    knowledge_override_emit_lock: tokio::sync::Mutex<()>,
    /// Folders turned off for a conversation whose choice could not be saved.
    /// They stay excluded from its retrieval until a later choice is saved.
    unsaved_knowledge_exclusions: Mutex<HashSet<(ConversationId, String)>>,
    /// Folders whose removal is queued or running. No conversation searches them.
    knowledge_folders_being_removed: Mutex<HashSet<String>>,
    running_work: RunningWork,
    /// Set once the MCP servers and other work for workspace windows have started. In
    /// Quick Ask mode that happens only when such a window joins.
    workspace_tasks_started: AtomicBool,
    partial_knowledge_search_notices: PartialKnowledgeSearchNotices,
    /// Whether the task that frees idle knowledge vectors is running.
    knowledge_vector_release_scheduled: AtomicBool,
    sync: sync::SyncRuntime,
    /// Unconfirmed `shale://mcp/install` proposals holding transient secrets off the UI thread.
    pending_mcp_installs: Mutex<open_target::PendingMcpInstalls>,
    /// Last installer path downloaded and SHA-256 verified during this session.
    verified_update_path: Mutex<Option<PathBuf>>,
}

/// Which notices about searches that did not compare all passages were shown.
#[derive(Debug, Default)]
struct PartialKnowledgeSearchNotices {
    /// The folders are larger than the memory for vectors.
    over_limit: AtomicBool,
    /// Other searches were using that memory.
    memory_in_use: AtomicBool,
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
        mut config: EngineConfig,
    ) -> (EngineHandle, CoreEventReceiver) {
        let (commands, cmd_rx) = CommandSender::channel();
        let (event_tx, event_rx) = core_event_channel();
        let event_broadcaster = LazyEventBroadcaster::default();
        let (notice_tx, notice_rx) = mpsc::channel(NOTICE_CAPACITY);
        let shutdown = CancellationToken::new();
        // Starts at 0: the RSS sampler takes the first sample off this cold-start thread, as
        // soon as a visible window shows it.
        let rss_bytes = Arc::new(AtomicU64::new(0));
        let (rss_control, rss_control_rx, rss_update_tx) = rss_telemetry_channel(0);
        let rss_poll_interval = config.rss_poll_interval;
        let initial_max_tool_rounds = config.max_tool_rounds;
        let active_arena_count = Arc::new(AtomicUsize::new(0));
        let active_background_task_count = Arc::new(AtomicUsize::new(0));
        let running_work = RunningWork::default();

        // Rows left `pending` or `streaming` are only known to be orphaned while
        // this engine owns the database. Otherwise they may be live replies of
        // another instance, which recovery would mark as cancelled.
        if config.instance_lock.is_none() {
            config.instance_lock = acquire_instance_lock(&store);
        }
        let owns_database = store.path().is_none() || config.instance_lock.is_some();
        let startup_max_seq = if owns_database {
            match store.max_message_seq() {
                Ok(seq) => Some(seq),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed to capture startup message seq cutoff; skipping crash recovery"
                    );
                    None
                }
            }
        } else {
            None
        };

        let audio = config
            .audio_backend
            .clone()
            .unwrap_or_else(native_audio_backend);
        let mcp = McpManager::with_oauth(
            self::web_tools::builtin_web_tool_specs(),
            Arc::clone(&secrets),
            Arc::clone(&store) as Arc<dyn McpOAuthIndexStore>,
            OAuthOptions::default(),
        );
        let state = Arc::new(EngineState {
            store,
            secrets,
            mcp: Arc::new(mcp),
            event_tx,
            event_broadcaster: event_broadcaster.clone(),
            notice_tx,
            config,
            shutdown: shutdown.clone(),
            streams: Mutex::new(StreamRegistry::new()),
            tree_cache: Mutex::new(TreeCache::new(MAX_CACHED_TREES, MAX_CACHED_TREE_BYTES)),
            #[cfg(test)]
            after_tree_load_hook: Mutex::new(None),
            lanes: Arc::new(KeyedLaneMap::new()),
            compactions: Mutex::new(CompactionRegistry::default()),
            background_tasks: Mutex::new(BackgroundTaskRegistry::new()),
            active_background_task_count: Arc::clone(&active_background_task_count),
            preview_files: Arc::default(),
            knowledge_index_jobs: Mutex::new(KnowledgeIndexJobs::default()),
            knowledge_folders_emit: tokio::sync::Mutex::new(()),
            database_maintenance_emit: tokio::sync::Mutex::new(()),
            search: SearchCoordinator::new(),
            drafts: DraftBook::default(),
            selection_seqs: Mutex::new(HashMap::new()),
            citation_check_seqs: Mutex::default(),
            active_arenas: Mutex::new(HashMap::new()),
            active_arena_count: Arc::clone(&active_arena_count),
            active_quick_asks: Mutex::new(HashMap::new()),
            audio,
            voice_runs: Mutex::new(VoiceRuns::default()),
            model_catalog: Mutex::new(initial_model_catalog_map()),
            model_catalog_by_provider: Mutex::new(HashMap::new()),
            tool_refusals: Mutex::new(HashSet::new()),
            last_runtime_scan: Mutex::new(None),
            provider_cache: Mutex::new(ProviderClientCache::default()),
            known_snapshot_secrets: Mutex::new(request_snapshots::KnownSnapshotSecrets::default()),
            key_saves: Arc::default(),
            session_only_keys_shown: AtomicBool::new(false),
            session_only_web_search_keys_shown: AtomicBool::new(false),
            http_client_pool: Arc::new(HttpClientPool::new()),
            local_model_pulls: Mutex::default(),
            saved_always_allow: Mutex::new(SavedAlwaysAllow::default()),
            pending_always_allow_revocations: Mutex::new(HashMap::new()),
            image_sizes: Mutex::new(HashMap::new()),
            preferences: Mutex::new(AppPreferences {
                max_tool_rounds: u32::try_from(initial_max_tool_rounds)
                    .unwrap_or(u32::MAX)
                    .clamp(
                        shale_core::MIN_MAX_TOOL_ROUNDS,
                        shale_core::MAX_MAX_TOOL_ROUNDS,
                    ),
                ..AppPreferences::default()
            }),
            preferences_loaded: AtomicBool::new(false),
            manually_renamed_conversations: Mutex::new(HashSet::new()),
            pending_message_deletions: Mutex::new(HashSet::new()),
            deleted_messages: Mutex::new(HashSet::new()),
            local_contexts: Mutex::default(),
            reported_omitted_images: Mutex::new(HashSet::new()),
            reported_smaller_images: Mutex::new(HashSet::new()),
            reported_semantic_fallback: Mutex::new(None),
            budget_alert_state: Mutex::new(BudgetAlertState::default()),
            active_cost_period: Mutex::new(CostPeriod::Last30Days),
            rating_queue: self::ratings::RatingQueue::default(),
            cost_cache: Mutex::new(None),
            cost_failure_notified: AtomicBool::new(false),
            schema_changed_emitted: AtomicBool::new(false),
            knowledge_override_emit_lock: tokio::sync::Mutex::new(()),
            unsaved_knowledge_exclusions: Mutex::new(HashSet::new()),
            knowledge_folders_being_removed: Mutex::new(HashSet::new()),
            partial_knowledge_search_notices: PartialKnowledgeSearchNotices::default(),
            knowledge_vector_release_scheduled: AtomicBool::new(false),
            running_work: running_work.clone(),
            workspace_tasks_started: AtomicBool::new(false),
            sync: sync::SyncRuntime::default(),
            pending_mcp_installs: Mutex::default(),
            verified_update_path: Mutex::new(None),
        });

        // RSS sampler task: paused, with no timer armed, until a focused, visible window
        // shows the performance chip.
        rt.spawn(run_rss_sampler(
            rss_poll_interval,
            Arc::clone(&rss_bytes),
            rss_control_rx,
            rss_update_tx.clone(),
            shutdown.clone(),
            sample_process_rss_bytes,
        ));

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

        // Releases finished replies once no pending tree read can need them.
        rt.spawn(terminal_snapshots::run_terminal_snapshot_expiry(
            Arc::clone(&state),
        ));

        // Evicts unclaimed windowless MCP install proposals once their TTL elapses,
        // zeroizing transient secrets without arming idle timers.
        rt.spawn(open_target::run_pending_mcp_install_expiry(Arc::clone(
            &state,
        )));

        // Main command loop + startup bootstrap.
        let loop_state = Arc::clone(&state);
        let refused_tx = commands.refused_tx.clone();
        let engine_loop_handle = rt.spawn(async move {
            run_engine_loop(loop_state, cmd_rx, refused_tx, startup_max_seq).await;
        });

        let handle = EngineHandle {
            commands,
            event_broadcaster,
            notice_rx: Some(notice_rx),
            rss_bytes,
            rss_control,
            rss_update_tx,
            active_arena_count,
            active_background_task_count,
            running_work,
            shutdown_token: shutdown,
            state: Arc::downgrade(&state),
            runtime_handle: rt.clone(),
            engine_loop_handle: Some(engine_loop_handle),
            runtime: None,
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
        self.forward_notice(&event);
        self.emit_image_sizes_for(&event);
        self.event_broadcaster.send(&event);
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

    fn notify_window(
        &self,
        window_id: WindowId,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.emit(CoreEvent::WindowNotification {
            window_id,
            level,
            title: title.into(),
            message: message.into(),
        });
    }

    /// Tells the user once which of their settings a model does not take.
    fn notify_ignored_params(
        &self,
        client: &dyn shale_providers::LlmProvider,
        model_id: &str,
        params: &ModelParams,
    ) {
        let ignored = client.take_ignored_params(model_id, params);
        if !ignored.is_empty() {
            self.notify(
                NotificationLevel::Info,
                "Setting Not Used",
                format!(
                    "{model_id} does not accept: {}. Its own default applies.",
                    ignored.join(", ")
                ),
            );
        }
    }

    /// Warns about images that were left out of a message. Does nothing if there are none.
    fn notify_images_not_sent(&self, omitted: &[String]) {
        if !omitted.is_empty() {
            self.notify(
                NotificationLevel::Warning,
                "Image Not Sent",
                images::omitted_images_warning(omitted),
            );
        }
    }

    /// Tells the user which images were made smaller. Does nothing if there are none.
    fn notify_images_made_smaller(&self, smaller: &[SmallerImage]) {
        if !smaller.is_empty() {
            self.notify(
                NotificationLevel::Info,
                if smaller.len() == 1 {
                    "Image Made Smaller"
                } else {
                    "Images Made Smaller"
                },
                images::smaller_images_notice(smaller),
            );
        }
    }

    pub(super) fn handle_schema_changed_underneath(&self, found: i64, supported: i64) {
        if !self.schema_changed_emitted.swap(true, Ordering::AcqRel) {
            tracing::error!(
                found,
                supported,
                "database schema migrated by a newer Shale version; stopping writes"
            );
            self.emit(CoreEvent::SchemaChangedUnderneath { found, supported });
        }
    }

    fn report_persistence_error(&self, context: &str, err: impl std::fmt::Display) {
        if let Some((found, supported)) = self.store.schema_changed_underneath() {
            self.handle_schema_changed_underneath(found, supported);
            return;
        }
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

    fn begin_citation_check(&self, conversation_id: ConversationId) -> u64 {
        let mut seqs = self
            .citation_check_seqs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        seqs.next = seqs.next.wrapping_add(1);
        let generation = seqs.next;
        seqs.by_conversation.insert(conversation_id, generation);
        generation
    }

    fn is_current_citation_check(&self, conversation_id: ConversationId, generation: u64) -> bool {
        let seqs = self
            .citation_check_seqs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        seqs.by_conversation.get(&conversation_id).copied() == Some(generation)
    }

    fn forget_citation_checks(&self, conversation_id: ConversationId) {
        let mut seqs = self
            .citation_check_seqs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        seqs.by_conversation.remove(&conversation_id);
    }

    fn emit_citations_if_current(
        &self,
        conversation_id: ConversationId,
        generation: u64,
        message_id: MessageId,
        citations: Vec<shale_core::KnowledgeCitation>,
    ) -> bool {
        if self.is_conversation_deleted(conversation_id) {
            return false;
        }
        // Emit under the lock so a stale check cannot overtake a newer one between
        // the generation check and enqueueing the event.
        let seqs = self
            .citation_check_seqs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if seqs.by_conversation.get(&conversation_id).copied() != Some(generation) {
            return false;
        }
        self.emit(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id,
            message_id,
            citations,
        });
        true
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

    /// Runs `make_fut(conversation_ids)` on `LaneKey::Folders` while placing barriers on
    /// every affected `LaneKey::Conversation(id)` lane in a single atomic enqueue.
    fn enqueue_folders_with_conversations<F, Fut>(
        &self,
        conversation_ids: Vec<ConversationId>,
        make_fut: F,
    ) where
        F: FnOnce(Vec<ConversationId>) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let barrier_keys: Vec<_> = conversation_ids
            .iter()
            .copied()
            .map(LaneKey::Conversation)
            .collect();
        self.lanes.enqueue_with_barriers(
            LaneKey::Folders,
            barrier_keys,
            &self.shutdown,
            make_fut(conversation_ids),
        );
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
