//! Events from the engine to the UI, and the messages that some of them show.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::analytics::{CostPeriod, CostSummary, SearchHit};
use crate::arena::{ArenaColumn, ArenaLeaderboard, ArenaSession, ArenaSessionSummary};
use crate::context_budget::SpendScope;
use crate::draft::{ComposerTarget, UnsentDraft};
use crate::elicitation::ElicitationRequest;
use crate::folder_setup::FolderSaveOutcome;
use crate::html_export::HtmlExportReport;
use crate::ids::{
    ArenaSessionId, ConversationId, McpRequestId, MessageId, PresetId, ProviderId, VoiceSessionId,
    WindowId,
};
use crate::library::LibraryTransferUpdate;
use crate::local_models::{InstalledLocalModel, LocalModelPullOutcome, LocalModelPullProgress};
use crate::mcp::{McpServerAuth, McpServerConfig, McpServerStatus, McpToolSpec, ToolCallRecord};
use crate::mcp_context::McpCatalog;
use crate::preset::AssistantPreset;
use crate::prompts::PromptTemplate;
use crate::provider::{
    ModelInfo, ModelParams, ProviderConfig, ProviderKind, ResponseLatency, TokenUsage,
};
use crate::rating::{ModelRatings, RatedReply, ReplyRating};
use crate::reply_pricing::ReplyPricing;
use crate::request_snapshot::MessageRequestSnapshot;
use crate::save::{FileIdentity, SavePermission};
use crate::theme::ShaleThemeTokens;
use crate::tree::{
    Attachment, Conversation, ConversationTree, Folder, Message, MessageStatus, ModelBinding,
    StreamErrorKind,
};
use crate::usage_by_day::UsageByDay;
use crate::vision::ModelVisionSupport;
use crate::voice::{AudioCapability, DictationStatus, ReadAloudStatus};
use crate::web_search::WebSearchBackend;

use super::knowledge::{
    ConversationKnowledgeOverride, KnowledgeCitation, KnowledgeFolderProposal,
    KnowledgeFolderSummary, KnowledgeIndexRun, KnowledgePreviewHit,
};
use super::preferences::{AppPreferences, PreferenceChange};
use super::{
    ArenaRequest, ConversationSummary, DiscoveredRuntimeSummary, ExportFormat, GlobalHotkeyStatus,
    ImportSummary, IndexedFileEntry, NotificationLevel, SearchIndexStatus, StoredData, SyncStatus,
    TokenMeasurement, ToolRefusal, UpdateCheckStatus, UpdateDownloadStatus,
};

/// Events emitted by the background engine and consumed by the UI thread.
// Events are short-lived and queued in bounded channels, matching `AppCommand`.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CoreEvent {
    /// Initial or refreshed list of sidebar conversations and folders.
    ConversationsLoaded {
        conversations: Vec<ConversationSummary>,
        folders: Vec<Folder>,
    },
    /// Full conversation tree loaded in response to selection, fork, import, or bootstrap.
    ConversationLoaded { tree: Box<ConversationTree> },
    /// Newly persisted conversation tree emitted in response to [`AppCommand::CreateConversation`].
    ConversationCreated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        tree: Box<ConversationTree>,
    },
    /// Creation failure emitted in response to [`AppCommand::CreateConversation`].
    ConversationCreateFailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        error: String,
    },
    /// Answer to [`AppCommand::LoadComposerDraft`] for the window that asked. Empty when the chat
    /// has no draft or another window already shows it.
    ComposerDraftLoaded {
        window_id: WindowId,
        request_seq: u64,
        draft: UnsentDraft,
    },
    /// A message could not be saved and is not part of the conversation. The engine has put it
    /// back into the chat's draft, where [`AppCommand::LoadComposerDraft`] finds it.
    SendRejected { conversation_id: ConversationId },
    /// An edited message could not be saved. The conversation is unchanged.
    EditRejected {
        conversation_id: ConversationId,
        target_message_id: MessageId,
        content: String,
        attachments: Vec<Attachment>,
    },
    /// A conversation that a window asked to open (by selection or promotion) could not
    /// be loaded, so that window must stop waiting for it.
    ConversationLoadFailed {
        /// Window that asked for it; `None` is the primary window.
        window_id: Option<WindowId>,
        conversation_id: ConversationId,
    },
    /// Conversation metadata (title, pin state, active leaf, timestamp) changed.
    ConversationUpdated { conversation: Conversation },
    /// An [`AppCommand::SetConversationSelection`] could not be stored. Carries its values, so
    /// that the window that sent it stops waiting for the confirmation.
    ConversationSelectionNotSaved {
        conversation_id: ConversationId,
        preset_id: Option<PresetId>,
        model: Box<ModelBinding>,
        params: Box<ModelParams>,
    },
    /// Incremental sidebar upsert for a single conversation summary.
    ///
    /// Emitted instead of resending the entire conversation list via
    /// [`CoreEvent::ConversationsLoaded`] after single-conversation mutations
    /// or completed turns.
    ConversationSummaryUpdated { summary: ConversationSummary },
    /// Answers [`AppCommand::SaveFolderSetup`]. If the settings were saved, the new folder
    /// list was sent before.
    FolderSaveFinished {
        window_id: WindowId,
        request_id: u64,
        outcome: FolderSaveOutcome,
    },
    /// A conversation was removed from storage.
    ConversationDeleted { conversation_id: ConversationId },
    /// Answer to [`AppCommand::CountConversationBranches`].
    ConversationBranchesCounted {
        conversation_id: ConversationId,
        branch_count: usize,
    },
    /// A message deletion was requested in some window and waits for its turn. Repeated for
    /// every unanswered deletion after [`AppCommand::SyncWindowState`].
    MessageDeletePending {
        conversation_id: ConversationId,
        message_id: MessageId,
    },
    /// A message and every reply below it were removed from storage.
    MessageDeleted {
        conversation_id: ConversationId,
        /// Root of the removed subtree.
        message_id: MessageId,
        /// Active leaf after the removal, or `None` if the conversation is now empty.
        active_leaf: Option<MessageId>,
    },
    /// A requested message deletion was refused or failed, and nothing was removed. The reason
    /// arrives as a separate [`CoreEvent::Notification`].
    MessageDeleteFailed {
        conversation_id: ConversationId,
        message_id: MessageId,
    },
    /// A new message node was inserted into the active or background conversation.
    MessageAdded {
        conversation_id: ConversationId,
        message: Box<Message>,
    },
    /// A new message node was saved on a branch that is not open. The open branch and its scroll
    /// position stay as they are.
    InactiveMessageAdded {
        conversation_id: ConversationId,
        message: Box<Message>,
    },
    /// New input for the context gauge.
    TokensMeasured(TokenMeasurement),
    /// Incremental streamed text and/or reasoning chunk for an assistant message.
    StreamDelta {
        conversation_id: ConversationId,
        message_id: MessageId,
        text_delta: String,
        reasoning_delta: Option<String>,
    },
    /// The streamed text from byte `content_start` on was reasoning, so it moves
    /// to the end of the message's reasoning
    /// (see [`move_text_to_reasoning`](crate::move_text_to_reasoning)).
    StreamTextWasReasoning {
        conversation_id: ConversationId,
        message_id: MessageId,
        content_start: usize,
    },
    /// An assistant message received a generated image.
    MessageAttachmentAdded {
        conversation_id: ConversationId,
        message_id: MessageId,
        attachment: Box<Attachment>,
    },
    /// A streaming assistant reply entered a tool-calling round (`1`-based).
    ToolRoundProgress {
        conversation_id: ConversationId,
        message_id: MessageId,
        round: u32,
        max_rounds: u32,
    },
    /// A stream failed before emitting output and switched to a configured fallback target.
    StreamFallback {
        conversation_id: ConversationId,
        message_id: MessageId,
        provider_id: ProviderKind,
        model_id: String,
        fallback_from_model: String,
        pricing: Option<ReplyPricing>,
    },
    /// Streaming finished (completed or cancelled) with final metrics.
    StreamFinished {
        conversation_id: ConversationId,
        message_id: MessageId,
        usage: Option<TokenUsage>,
        latency: Option<ResponseLatency>,
        /// Price of the reply, see [`crate::Message::pricing`].
        pricing: Option<ReplyPricing>,
        status: MessageStatus,
    },
    /// Older messages were omitted from the outgoing request to fit the model's context window.
    StreamContextTrimmed {
        conversation_id: ConversationId,
        message_id: MessageId,
        dropped_count: usize,
    },
    /// Streaming failed with an actionable, secret-free error message.
    StreamError {
        conversation_id: ConversationId,
        message_id: MessageId,
        error: String,
        /// Classified error category for recovery actions and persistence.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<StreamErrorKind>,
        /// Usage of the tool rounds that finished before the failure, which were billed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
    },
    /// A finished reply could not be written to storage and is kept only in memory
    /// (`saved: false`), or was written by a later attempt (`saved: true`).
    ReplySaveStateChanged {
        conversation_id: ConversationId,
        message_id: MessageId,
        saved: bool,
    },
    /// A new multi-model arena session has started in `window_id`.
    ArenaStarted {
        window_id: WindowId,
        session: Box<ArenaSession>,
    },
    /// An Arena prompt was not sent because it is unclear which provider cards it is meant for.
    ///
    /// Nothing was stored or sent. `window_id` puts the text back. Chat messages come back as
    /// [`Self::SendRejected`] and [`Self::EditRejected`].
    ArenaPromptReturned { window_id: WindowId, prompt: String },
    /// An Arena request was not sent, because its chat ran on this computer or the local network
    /// and `columns` are hosted. `window_id` asks the user.
    ArenaLeavesDevice {
        window_id: WindowId,
        request: ArenaRequest,
        columns: Vec<usize>,
    },
    /// Incremental streamed delta for one column in an arena session.
    ArenaDelta {
        session_id: ArenaSessionId,
        column_index: usize,
        text_delta: String,
        reasoning_delta: Option<String>,
    },
    /// The text streamed so far for one arena column was reasoning.
    ArenaTextWasReasoning {
        session_id: ArenaSessionId,
        column_index: usize,
    },
    /// One column of an arena session received a generated image.
    ArenaAttachmentAdded {
        session_id: ArenaSessionId,
        column_index: usize,
        attachment: Box<Attachment>,
    },
    /// One column of an arena session finished streaming.
    ArenaColumnFinished {
        session_id: ArenaSessionId,
        column_index: usize,
        usage: Option<TokenUsage>,
        latency: Option<ResponseLatency>,
        cost_usd: Option<f64>,
        /// Price of the reply, see [`crate::Message::pricing`].
        pricing: Option<ReplyPricing>,
        status: MessageStatus,
        /// Classified error category when `status` is [`MessageStatus::Error`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<StreamErrorKind>,
    },
    /// One column of an arena session was cleared and is running again.
    ArenaColumnRestarted {
        session_id: ArenaSessionId,
        column_index: usize,
        column: Box<ArenaColumn>,
    },
    /// Messages were added to a conversation beside its active path.
    ///
    /// `active_leaf` is the message whose branch becomes active, or `None` to keep the current one.
    BranchesAdded {
        conversation_id: ConversationId,
        messages: Vec<Message>,
        active_leaf: Option<MessageId>,
    },
    /// Arena winner recorded.
    ArenaWinnerPicked {
        session_id: ArenaSessionId,
        column_index: usize,
        /// Whether model identities were hidden under blind mode when the vote was cast.
        #[serde(default)]
        blind: bool,
    },
    /// Every column of an arena session has ended and its result is stored, so the session
    /// can now be reopened or deleted from any window.
    ArenaRunEnded { session_id: ArenaSessionId },
    /// Persisted arena sessions, newest first, in reply to [`AppCommand::ListArenaSessions`].
    ArenaSessionsListed {
        window_id: WindowId,
        sessions: Vec<ArenaSessionSummary>,
        /// Whether older sessions exist beyond the requested limit.
        has_more: bool,
    },
    /// [`AppCommand::ListArenaSessions`] failed, so no list will follow.
    ArenaSessionsListFailed { window_id: WindowId },
    /// A persisted arena session was loaded in reply to [`AppCommand::OpenArenaSession`].
    ArenaSessionLoaded {
        window_id: WindowId,
        session: Box<ArenaSession>,
        /// Number of messages the run continued, when it has a [`ArenaSession::context`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_message_count: Option<usize>,
    },
    /// A persisted arena session no longer exists.
    ArenaSessionDeleted { session_id: ArenaSessionId },
    /// Aggregated Arena leaderboard computed across persisted voted sessions.
    ArenaLeaderboard { leaderboard: ArenaLeaderboard },
    /// Computing the Arena leaderboard failed, so no snapshot will follow.
    ArenaLeaderboardFailed,
    /// The stored rating of `reply` is now `rating` (`None` if it was taken back).
    ReplyRated {
        reply: RatedReply,
        rating: Option<ReplyRating>,
    },
    /// Ratings per provider and model for replies written in `period`.
    RatingSummaryUpdated {
        period: CostPeriod,
        by_model: Vec<ModelRatings>,
    },
    /// Incremental streamed text delta for an in-place Quick Ask request.
    QuickAskDelta {
        window_id: WindowId,
        request_id: u64,
        text_delta: String,
        reasoning_delta: Option<String>,
    },
    /// The text streamed so far for a Quick Ask request was reasoning.
    QuickAskTextWasReasoning {
        window_id: WindowId,
        request_id: u64,
    },
    /// An in-place Quick Ask stream finished (completed or cancelled).
    QuickAskCompleted {
        window_id: WindowId,
        request_id: u64,
        usage: Option<TokenUsage>,
        latency: Option<ResponseLatency>,
        /// Price of the reply, see [`crate::Message::pricing`].
        pricing: Option<ReplyPricing>,
        status: MessageStatus,
    },
    /// An in-place Quick Ask stream failed with an actionable, secret-free error message.
    QuickAskError {
        window_id: WindowId,
        request_id: u64,
        error: String,
        /// Classified error category for recovery actions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<StreamErrorKind>,
    },
    /// The save asked for by [`AppCommand::PromoteQuickAsk`] failed, and nothing was stored.
    QuickAskPromotionFailed {
        conversation_id: ConversationId,
        error: String,
    },
    /// A global hotkey or external trigger requested opening and focusing Quick Ask.
    QuickAskTriggered,
    /// An MCP tool call requires explicit user approval before execution.
    ToolApprovalRequested {
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call: ToolCallRecord,
    },
    /// An MCP tool call transitioned state (approved, denied, or completed with output).
    ToolCallUpdated {
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call: ToolCallRecord,
    },
    /// MCP server connection states and discovered tool schemas updated.
    ///
    /// Server configs are always passed through [`McpServerConfig::redacted_for_ui`]
    /// so plaintext credentials never cross into UI state.
    McpServersUpdated {
        servers: Vec<(McpServerConfig, McpServerStatus)>,
        tools: Vec<McpToolSpec>,
    },
    /// Ids of the MCP servers that [`AppCommand::SetMcpServersPaused`] would bring back.
    McpPausedServersUpdated { server_ids: Vec<String> },
    /// Prompts and resources offered by connected MCP servers updated.
    McpCatalogUpdated { catalog: McpCatalog },
    /// An MCP prompt or resource is ready for the composer that requested it.
    ///
    /// Text is already size-capped and labelled as external content.
    McpContextReady {
        request_id: McpRequestId,
        /// Prompt text to insert into the composer draft.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        composer_text: Option<String>,
        attachments: Vec<Attachment>,
        /// Parts that could not be attached, with secret-free reasons.
        #[serde(default)]
        warnings: Vec<String>,
    },
    /// An MCP prompt or resource request failed with a secret-free message.
    McpContextFailed {
        request_id: McpRequestId,
        error: String,
    },
    /// Suggestions for an MCP argument (empty when the server has none).
    McpCompletionsReady {
        request_id: McpRequestId,
        values: Vec<String>,
    },
    /// OAuth sign-in state of every remote MCP server that supports it.
    McpAuthUpdated { servers: Vec<McpServerAuth> },
    /// Every MCP request for user input that is still waiting, oldest first.
    ///
    /// Always the complete list, so a request that was answered, withdrawn by
    /// its server, or ended with its tool call disappears from the UI.
    McpElicitationsUpdated { requests: Vec<ElicitationRequest> },
    /// Full-text search hits returned along with server-side query latency,
    /// scoped to the originating window and request sequence.
    SearchResults {
        window_id: WindowId,
        request_seq: u64,
        query: String,
        hits: Vec<SearchHit>,
        elapsed_ms: u64,
        /// Zero-based offset this page starts at (`0` replaces shown hits; `> 0` appends).
        #[serde(default)]
        offset: usize,
        /// Whether more matching rows exist past `offset + hits.len()`.
        #[serde(default)]
        has_more: bool,
        /// Whether trailing query terms or unspaced characters past the cap were ignored.
        #[serde(default)]
        query_truncated: bool,
    },
    /// Expanded hits for a single conversation in grouped Global Search.
    SearchConversationHits {
        window_id: WindowId,
        request_seq: u64,
        group_seq: u64,
        conversation_id: ConversationId,
        hits: Vec<SearchHit>,
        #[serde(default)]
        offset: usize,
        #[serde(default)]
        has_more: bool,
    },
    /// A full-text search failed. Only the originating window reports it.
    SearchFailed {
        window_id: WindowId,
        request_seq: u64,
        /// Set when a grouped-chat expansion failed or was evicted; lets the UI match `search_group_seq`.
        #[serde(default)]
        group_seq: Option<u64>,
        message: String,
    },
    /// Conversation search started or stopped covering every stored message.
    ///
    /// `SearchResults` that can miss messages always follow a status other than
    /// [`SearchIndexStatus::Ready`] and are never sent after `Ready`.
    SearchIndexStatusChanged { status: SearchIndexStatus },
    /// Available model catalog updated for a provider.
    ModelsUpdated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        models: Vec<ModelInfo>,
    },
    /// Models installed on a local runtime.
    LocalModelsListed {
        provider_id: ProviderId,
        models: Vec<InstalledLocalModel>,
    },
    /// The models installed on a local runtime could not be listed.
    LocalModelsListFailed {
        provider_id: ProviderId,
        error: String,
    },
    /// A model download moved on. Sent a few times per second at most.
    LocalModelPullProgressed {
        provider_id: ProviderId,
        model: String,
        progress: LocalModelPullProgress,
    },
    /// A model download completed, was stopped, or failed.
    LocalModelPullEnded {
        provider_id: ProviderId,
        model: String,
        outcome: LocalModelPullOutcome,
    },
    /// Image support that providers reported for their models before this session.
    ///
    /// Model lists are not kept across restarts, so this covers a provider until its list is
    /// loaded again. Replaces everything sent earlier.
    ModelVisionSupportLoaded {
        support: HashMap<ProviderId, ModelVisionSupport>,
    },
    /// Every model whose server is currently known to refuse tools. Replaces the previous list.
    ToolRefusalsUpdated { refusals: Vec<ToolRefusal> },
    /// Configured providers and which providers have a saved keychain or env credential.
    ProvidersUpdated {
        providers: Vec<ProviderConfig>,
        configured_keys: Vec<ProviderKind>,
        #[serde(default)]
        configured_provider_ids: Vec<ProviderId>,
        /// Providers whose key is held in memory only. See [`crate::SecretStore::is_session_only`].
        #[serde(default)]
        session_only_provider_ids: Vec<ProviderId>,
    },
    /// Providers without a known key whose saved key could not be read, for example because the OS
    /// keychain is locked or has not answered. Sent right before each [`Self::ProvidersUpdated`],
    /// which does not list them as configured.
    ProviderKeysUnreadable { provider_ids: Vec<ProviderId> },
    /// Assistant presets updated.
    PresetsUpdated {
        presets: Vec<AssistantPreset>,
        active_preset_id: Option<PresetId>,
    },
    /// A preset could not be saved. [`CoreEvent::PresetsUpdated`] with the stored presets follows.
    PresetNotSaved { preset: AssistantPreset },
    /// Stored data could not be read, so the event that brings it will not come.
    StoredDataUnreadable { data: StoredData, reason: String },
    /// Reusable `/` slash-command prompt templates updated.
    PromptTemplatesUpdated { templates: Vec<PromptTemplate> },
    /// Persisted user preferences loaded or updated.
    PreferencesLoaded { preferences: AppPreferences },
    /// A change of the preferences was not saved. A notification tells the user why.
    PreferencesNotSaved,
    /// An [`AppCommand::ChangePreference`] could not be saved. The user is told separately.
    PreferenceChangeFailed { change: PreferenceChange },
    /// The MCP tools that run without asking, as `"{server_id}::{tool_name}"` keys.
    ///
    /// Sent to every window as soon as a grant changes, which can be before the
    /// change is saved, and after each [`Self::PreferencesLoaded`]. Replaces the
    /// list in there.
    AlwaysAllowChanged {
        granted: Vec<String>,
        /// Tools that ask again although the grant could not be removed from
        /// disk, so that it can come back after a restart.
        unsaved_revocations: Vec<String>,
    },
    /// Registered local knowledge folders list updated.
    KnowledgeFoldersUpdated {
        folders: Vec<KnowledgeFolderSummary>,
    },
    /// A dropped or pasted folder needs the user's confirmation. Nothing has been
    /// registered or indexed yet.
    KnowledgeFolderProposed {
        window_id: WindowId,
        proposal: KnowledgeFolderProposal,
    },
    /// Progress of a queued or running knowledge folder index, throttled by the
    /// engine. `total` is `0` until the folder has been scanned.
    KnowledgeIndexProgress {
        folder_id: String,
        done: usize,
        total: usize,
    },
    /// No index is queued or running for this knowledge folder any more, whether
    /// the last one completed, failed, or was cancelled.
    KnowledgeIndexEnded { folder_id: String },
    /// Every knowledge folder index queued or running right now. Sent when a window
    /// resyncs, so it replaces whatever progress that window still shows.
    KnowledgeIndexesRunning { indexes: Vec<KnowledgeIndexRun> },
    /// Complete set of per-conversation knowledge folder overrides. Replaces any
    /// previously received set.
    ConversationKnowledgeOverridesUpdated {
        overrides: Vec<ConversationKnowledgeOverride>,
    },
    /// Knowledge excerpts are about to be sent to a provider whose base URL is not
    /// on loopback. A loopback program that passes them on cannot be recognized.
    /// Repeated for each such turn until [`AppCommand::AcknowledgeKnowledgeDisclosure`]
    /// is saved.
    KnowledgeDisclosureRequired { provider_name: String },
    /// A knowledge folder finished incremental indexing.
    KnowledgeFolderIndexed {
        folder_id: String,
        /// Name to show, or `None` when the folder could not be read.
        #[serde(default)]
        folder_name: Option<String>,
        /// New or changed files written in this run.
        files_indexed: usize,
        /// Chunks written in this run.
        chunks_indexed: usize,
        /// Chunks stored with a new semantic vector in this run.
        #[serde(default)]
        semantic_chunks_embedded: usize,
        /// Chunks still lacking a semantic vector after this run tried to embed them.
        #[serde(default)]
        semantic_chunks_failed: usize,
        /// Files that could not be indexed, including online-only ones.
        files_skipped: usize,
        /// Files taken out of the index in this run.
        files_removed: usize,
        /// Files in the index after this run.
        doc_count: u64,
        /// Chunks in the index after this run.
        chunk_count: u64,
        elapsed_ms: u64,
    },
    /// Search backends that currently have a stored API key.
    WebSearchKeysUpdated {
        configured: Vec<WebSearchBackend>,
        /// The configured ones whose key is held in memory only. See
        /// [`crate::SecretStore::is_session_only`].
        #[serde(default)]
        session_only: Vec<WebSearchBackend>,
    },
    /// Complete list of knowledge and web citations for an assistant message,
    /// replacing any list sent earlier for the same message.
    KnowledgeCitationsLoaded {
        conversation_id: ConversationId,
        message_id: MessageId,
        citations: Vec<KnowledgeCitation>,
    },
    /// Live `@knowledge` passage preview hits for composer autocomplete.
    KnowledgePreviewResults {
        query: String,
        hits: Vec<KnowledgePreviewHit>,
    },
    /// Indexed files across local knowledge folders for `@file` composer autocomplete.
    IndexedFilesLoaded { files: Vec<IndexedFileEntry> },
    /// An off-thread file ingestion or `@url` fetch produced a ready composer attachment.
    ///
    /// Events are broadcast to every window. Only the window named by `window_id` may
    /// attach the content; otherwise it could be sent from an unrelated conversation.
    ContextAttachmentReady {
        window_id: WindowId,
        /// The composer a local file was chosen for. `None` for a page, which `source_url`
        /// matches with the text that asked for it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<ComposerTarget>,
        attachment: Attachment,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_url: Option<String>,
    },
    /// An off-thread file ingestion or `@url` fetch failed cleanly without blocking the UI.
    ///
    /// The window named by `window_id` shows the warning toast itself, because a
    /// [`CoreEvent::Notification`] would appear in every window.
    ContextAttachmentFailed {
        window_id: WindowId,
        label: String,
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_url: Option<String>,
    },
    /// Response to [`AppCommand::LoadAttachmentBlob`] with base64-encoded bytes, or `None` if missing.
    AttachmentBlobLoaded {
        sha256: String,
        data_base64: Option<String>,
    },
    /// Manual opt-in release update check completed.
    UpdateCheckCompleted { status: UpdateCheckStatus },
    /// Progress or terminal outcome of a SHA-256 verified update download.
    UpdateDownloadUpdated { status: UpdateDownloadStatus },
    /// Updated global hotkey daemon status, active backend, and diagnostics.
    GlobalHotkeyStatusUpdated { status: GlobalHotkeyStatus },
    /// Local loopback inference runtimes discovered.
    LocalRuntimesDiscovered {
        runtimes: Vec<DiscoveredRuntimeSummary>,
    },
    /// External app/IDE configuration imported cleanly with secret isolation.
    ExternalConfigImported {
        source_app: String,
        mcp_servers_imported: usize,
        providers_imported: usize,
    },
    /// An HTML export was saved, or its redactions were counted.
    HtmlExportReported { report: HtmlExportReport },
    /// Universal chat migration import completed.
    ImportCompleted { summary: ImportSummary },
    /// Whether a database restore now waits for the next start.
    DatabaseRestoreChanged { prepared: bool },
    /// Current local database compaction and maintenance status for Settings → Data.
    DatabaseMaintenanceStatusUpdated {
        status: super::DatabaseMaintenanceStatus,
    },
    /// Explicit manual database compaction finished, skipped, failed, or was cancelled.
    DatabaseCompactionFinished {
        result: super::DatabaseCompactionResult,
    },
    /// Non-destructive attachment-blob audit and orphan GC pass finished.
    AttachmentBlobGcFinished {
        summary: super::AttachmentBlobMaintenanceSummary,
    },
    /// Non-destructive attachment-blob audit and orphan GC pass failed.
    AttachmentBlobGcFailed { reason: String },
    /// Refreshed cost and token analytics summary for `period`.
    CostSummaryUpdated {
        #[serde(default)]
        period: CostPeriod,
        summary: CostSummary,
        /// Calendar-month ("This month") spend summary used by the sidebar
        /// meter so it stays independent of the Settings period chip.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        monthly_summary: Option<CostSummary>,
    },
    /// Usage per local calendar day and provider for `period`. Follows the
    /// [`CoreEvent::CostSummaryUpdated`] that was made from the same ledger entries.
    UsageByDayUpdated {
        period: CostPeriod,
        usage: UsageByDay,
    },
    /// The usage of `period` could not be read, so no [`CoreEvent::CostSummaryUpdated`] or
    /// [`CoreEvent::UsageByDayUpdated`] follows for this request.
    UsageByDayFailed { period: CostPeriod },
    /// Successfully parsed Zed themes ready to apply in the UI.
    ThemesImported { themes: Vec<ShaleThemeTokens> },
    /// Resolved secret store backend mode (OS keychain vs volatile session-only fallback).
    SecretStoreStatusChanged {
        volatile: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Monthly or session spend crossed a configured guardrail threshold (`80%`, `100%`).
    BudgetThresholdCrossed {
        scope: SpendScope,
        threshold_pct: u8,
        current_spend_usd: f64,
        budget_usd: f64,
    },
    /// A conversation branch was non-destructively compacted into a summary branch.
    BranchCompacted {
        conversation_id: ConversationId,
        summary_message_id: MessageId,
        compacted_count: usize,
        tokens_before: usize,
        tokens_after: usize,
    },
    /// Branch compaction failed, was cancelled, or had nothing to compact.
    BranchCompactionFailed {
        conversation_id: ConversationId,
        reason: String,
    },
    /// A dictation session changed state.
    DictationUpdated {
        session_id: VoiceSessionId,
        status: DictationStatus,
    },
    /// A read-aloud session changed state.
    ReadAloudUpdated {
        session_id: VoiceSessionId,
        message_id: MessageId,
        status: ReadAloudStatus,
    },
    /// Audio models offered by an endpoint, kept apart from the chat catalog in
    /// [`CoreEvent::ModelsUpdated`].
    AudioModelsListed {
        endpoint_url: String,
        capability: AudioCapability,
        models: Vec<String>,
    },
    /// What a save to the chosen path may replace. Answers
    /// [`AppCommand::CheckSaveDestination`] and is meant for that window only.
    SaveDestinationChecked {
        window_id: WindowId,
        request_id: u64,
        permission: SavePermission,
    },
    /// An export was not written, because its path holds a file that the user has not agreed to
    /// replace. Answers [`AppCommand::ExportConversationToConfirmedPath`] and is meant for the
    /// window that sent it only.
    ExportNeedsReplaceConfirmation {
        window_id: WindowId,
        conversation_id: ConversationId,
        format: ExportFormat,
        destination: PathBuf,
        /// The file that the question is about. The answer covers no other file.
        existing: FileIdentity,
    },
    /// A library export, preview or import has ended or needs an answer. Meant for the
    /// window that asked for it only.
    LibraryTransferUpdated {
        window_id: WindowId,
        update: Box<LibraryTransferUpdate>,
    },
    /// Multi-device sync was turned on or off, started, or finished.
    SyncStatusChanged { status: SyncStatus },
    /// Sync merged changes from other devices into these conversations.
    ///
    /// A window showing one of them should select it again to load the merge.
    ConversationsSynced {
        conversation_ids: Vec<ConversationId>,
    },
    /// Redacted provider request snapshot for `message_id`, or `None` when none was recorded
    /// (for example historical messages sent before capture existed or evicted by retention caps).
    MessageRequestLoaded {
        window_id: WindowId,
        request_seq: u64,
        conversation_id: ConversationId,
        message_id: MessageId,
        snapshot: Option<Box<MessageRequestSnapshot>>,
    },
    /// User-facing status toast notification.
    ///
    /// With several windows open, the app decides which of them shows it: see [`Notice`].
    Notification {
        level: NotificationLevel,
        title: String,
        message: String,
    },
    /// A toast for one window. [`CoreEvent::Notification`] appears in every window.
    WindowNotification {
        window_id: WindowId,
        level: NotificationLevel,
        title: String,
        message: String,
    },
    /// Another (newer) Shale process migrated the database schema while this
    /// instance was running. Writes are refused until restart.
    SchemaChangedUnderneath { found: i64, supported: i64 },
    /// Safe UI navigation action decoded from a validated `shale://` URL.
    OpenUrlActionRequested {
        /// Target window (`None` targets the primary window).
        window_id: Option<WindowId>,
        action: crate::open_target::OpenUiAction,
    },
    /// Opened local file awaiting explicit user confirmation before any import runs.
    ImportFileProposed {
        /// Target window (`None` targets the primary window).
        window_id: Option<WindowId>,
        proposal: crate::open_target::ImportFileProposal,
    },
    /// Redacted `shale://mcp/install` request awaiting explicit user confirmation.
    McpInstallProposed {
        /// Target window (`None` targets the primary window).
        window_id: Option<WindowId>,
        proposal: crate::open_target::McpInstallProposal,
    },
}

/// What a [`Notice`] is about, which decides the windows that show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeScope {
    /// No window in particular. Exactly one window shows it.
    App,
    /// Something that this window asked for.
    Window(WindowId),
    /// A conversation. Every window that has it open shows the notice.
    Conversation(ConversationId),
}

/// A toast that the engine asks for, with what it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub scope: NoticeScope,
    pub level: NotificationLevel,
    pub title: String,
    pub message: String,
    /// When `true`, windows already displaying the target conversation suppress this toast
    /// because the inline banner shows the error.
    pub only_when_hidden: bool,
}

/// Describes a finished index run: files in the index now, then what the run changed.
fn index_run_summary(total: u64, updated: usize, removed: usize, skipped: usize) -> String {
    let noun = if total == 1 { "file" } else { "files" };
    let changes: Vec<String> = [
        (updated, "updated"),
        (removed, "removed"),
        (skipped, "could not be indexed"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, what)| format!("{} {what}", group_thousands(count as u64)))
    .collect();
    let changes = if changes.is_empty() {
        "no changes".to_owned()
    } else {
        changes.join(", ")
    };
    format!("Up to date: {} {noun} ({changes})", group_thousands(total))
}

/// Writes `n` with a comma between each group of three digits.
fn group_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

impl CoreEvent {
    /// Returns the toast that this event asks for, if any.
    #[must_use]
    pub fn notice(&self) -> Option<Notice> {
        match self {
            Self::Notification {
                level,
                title,
                message,
            } => Some(Notice {
                scope: NoticeScope::App,
                level: *level,
                title: title.clone(),
                message: message.clone(),
                only_when_hidden: false,
            }),
            Self::StreamError {
                conversation_id,
                error,
                ..
            } => Some(Notice {
                scope: NoticeScope::Conversation(*conversation_id),
                level: NotificationLevel::Error,
                title: "Stream error".into(),
                message: error.clone(),
                only_when_hidden: true,
            }),
            Self::KnowledgeFolderIndexed {
                folder_name,
                files_indexed,
                semantic_chunks_embedded,
                semantic_chunks_failed,
                files_skipped,
                files_removed,
                doc_count,
                ..
            } => {
                let mut message =
                    index_run_summary(*doc_count, *files_indexed, *files_removed, *files_skipped);
                if *semantic_chunks_embedded > 0 || *semantic_chunks_failed > 0 {
                    message.push_str(&format!(
                        " · semantic: {semantic_chunks_embedded} embedded, {semantic_chunks_failed} failed"
                    ));
                }
                Some(Notice {
                    scope: NoticeScope::App,
                    level: if *semantic_chunks_failed > 0 {
                        NotificationLevel::Warning
                    } else {
                        NotificationLevel::Success
                    },
                    title: folder_name.as_ref().map_or_else(
                        || "Knowledge folder indexed".to_owned(),
                        |name| format!("Indexed “{name}”"),
                    ),
                    message,
                    only_when_hidden: false,
                })
            }
            _ => None,
        }
    }
}
