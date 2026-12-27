//! Commands from the UI to the engine.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use crate::analytics::{CostPeriod, SearchArchivedScope, SearchSort};
use crate::artifact::ArtifactRevision;
use crate::draft::ComposerTarget;
use crate::elicitation::ElicitationResponse;
use crate::folder_setup::{FolderSettings, ImportedSetupOffer};
use crate::html_export::HtmlExportOptions;
use crate::ids::{
    ArenaSessionId, ConversationId, ElicitationId, FolderId, McpRequestId, MessageId, PresetId,
    ProviderId, ToolCallId, VoiceSessionId, WindowId,
};
use crate::library::LibraryImportChoices;
use crate::mcp::McpServerConfig;
use crate::mcp_context::McpCompletionRef;
use crate::preset::AssistantPreset;
use crate::prompts::{PromptImportMode, PromptTemplate};
use crate::provider::{
    ModelParams, ModelPricing, ProviderConfig, ProviderKind, ResponseLatency, SecretKey, TokenUsage,
};
use crate::rating::{RatedReply, ReplyRating};
use crate::reply_pricing::ReplyPricing;
use crate::save::{FileIdentity, SavePermission};
use crate::tree::{Attachment, MessageStatus, ModelBinding, Role};
use crate::voice::{AudioCapability, VoiceConfig};
use crate::web_search::WebSearchBackend;

use super::preferences::{AppPreferences, KnowledgeEmbeddingConfig, PreferenceChange};
use super::{ActivePreset, ArenaTarget, ExportFormat, ExternalAppKind};

/// Commands emitted by the UI thread and handled asynchronously off-thread.
// Commands are few and short-lived, so the size of the largest one does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum AppCommand {
    /// Appends a user message and initiates streaming assistant generation.
    SendMessage {
        conversation_id: ConversationId,
        /// Optional explicit parent message to branch or reply from.
        ///
        /// When `None`, the engine appends to the conversation's active leaf at execution
        /// time so queued branch mutations (such as [`AppCommand::CompactBranch`] or
        /// [`AppCommand::SwitchBranch`]) take effect first.
        parent_id: Option<MessageId>,
        content: String,
        attachments: Vec<Attachment>,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: String,
        params: ModelParams,
        use_knowledge: bool,
        /// Preset active in the window that sends this. It limits the MCP servers of the reply.
        preset_id: ActivePreset,
    },
    /// Edits an existing message non-destructively on a new branch and streams a response.
    EditAndBranch {
        conversation_id: ConversationId,
        target_message_id: MessageId,
        new_content: String,
        attachments: Vec<Attachment>,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: String,
        params: ModelParams,
        use_knowledge: bool,
        /// See [`Self::SendMessage`].
        preset_id: ActivePreset,
    },
    /// Regenerates an assistant turn as a new sibling branch under the same user prompt.
    Regenerate {
        conversation_id: ConversationId,
        assistant_message_id: MessageId,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: String,
        params: ModelParams,
        use_knowledge: bool,
        /// See [`Self::SendMessage`].
        preset_id: ActivePreset,
    },
    /// Resumes an assistant reply that stopped early, appending to the same message.
    ///
    /// The model recorded on the message is used, so the reply keeps one author.
    /// `provider_id` only selects between configured instances of its provider.
    ContinueReply {
        conversation_id: ConversationId,
        assistant_message_id: MessageId,
        provider_id: Option<ProviderId>,
        params: ModelParams,
        use_knowledge: bool,
        /// See [`Self::SendMessage`].
        preset_id: ActivePreset,
    },
    /// Cancels an active generation stream or, if the conversation has none, its in-flight
    /// branch compaction and title regeneration.
    StopGeneration {
        conversation_id: ConversationId,
        message_id: Option<MessageId>,
    },
    /// Cancels an active Arena session without affecting chat streams or other sessions.
    StopArena { session_id: ArenaSessionId },
    /// Cancels one column of an Arena session and leaves the other columns streaming.
    StopArenaColumn {
        session_id: ArenaSessionId,
        column_index: usize,
    },
    /// Clears one finished, failed, or stopped Arena column and runs only that column again.
    RetryArenaColumn {
        window_id: WindowId,
        session_id: ArenaSessionId,
        column_index: usize,
        target: ArenaTarget,
        /// The user agreed that a chat that ran locally goes to the hosted `target`, see
        /// [`CoreEvent::ArenaLeavesDevice`].
        may_leave_device: bool,
    },
    /// Runs up to 4 models side-by-side on the same prompt.
    ///
    /// The run belongs to `window_id`: it replaces that window's earlier run, and no
    /// other window's.
    RunArena {
        window_id: WindowId,
        prompt: String,
        targets: Vec<ArenaTarget>,
    },
    /// Runs up to 4 models side-by-side on the next turn of an existing conversation.
    ///
    /// Every column receives the path from the root to `leaf_id` followed by `prompt`.
    RunArenaFromConversation {
        window_id: WindowId,
        conversation_id: ConversationId,
        leaf_id: MessageId,
        prompt: String,
        targets: Vec<ArenaTarget>,
        use_knowledge: bool,
        /// Hosted columns for which the user agreed that a chat that ran locally goes there, see
        /// [`CoreEvent::ArenaLeavesDevice`].
        may_leave_device: Vec<usize>,
    },
    /// Records the user's preferred column in an arena session.
    ///
    /// For a run that continues a conversation, this also adds the prompt and every completed
    /// column to that conversation as sibling branches, with the winner as the active one.
    PickArenaWinner {
        session_id: ArenaSessionId,
        column_index: usize,
        /// Whether model identities were hidden under blind mode when the vote was cast.
        blind: bool,
    },
    /// Lists up to `limit` persisted arena sessions, newest first.
    ListArenaSessions { window_id: WindowId, limit: usize },
    /// Loads a persisted arena session so it can be viewed again.
    OpenArenaSession {
        window_id: WindowId,
        session_id: ArenaSessionId,
    },
    /// Permanently deletes a persisted arena session.
    DeleteArenaSession { session_id: ArenaSessionId },
    /// Requests aggregated Arena win/loss, win-rate, Elo, latency, cost, and head-to-head rankings.
    LoadArenaLeaderboard,
    /// Rates a finished chat reply or Arena column, replacing any earlier rating.
    /// `None` takes the rating back, together with its note.
    RateReply {
        reply: RatedReply,
        rating: Option<ReplyRating>,
    },
    /// Streams an ephemeral Quick Ask response in place inside the Quick Ask overlay.
    ///
    /// `params` are used as sent, because each window has its own model, parameters and preset.
    RunQuickAsk {
        window_id: WindowId,
        request_id: u64,
        prompt: String,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: String,
        params: ModelParams,
    },
    /// Cancels `window_id`'s active in-place Quick Ask stream, if any. Other windows'
    /// streams are never affected, even when `request_id` is `None`.
    CancelQuickAsk {
        window_id: WindowId,
        request_id: Option<u64>,
    },
    /// Promotes a Quick Ask (or Arena) exchange into a full persisted conversation.
    ///
    /// Also cancels `window_id`'s own in-flight Quick Ask stream, if any.
    PromoteQuickAsk {
        window_id: WindowId,
        /// Optional pre-allocated conversation ID so the initiating window can
        /// correlate the resulting `ConversationLoaded` event without hijacking
        /// other open windows.
        conversation_id: Option<ConversationId>,
        prompt: String,
        response: String,
        /// Optional reasoning / thinking trace streamed alongside `response`.
        reasoning: Option<String>,
        /// Final status of `response`, stored with it. `None` with an empty
        /// `response` means the prompt was never answered, so the engine asks it.
        response_status: Option<MessageStatus>,
        /// Text the user typed after asking. It is stored with the conversation and comes back
        /// as [`CoreEvent::ComposerDraftLoaded`] when that conversation is selected.
        unsent_draft: Option<String>,
        /// Card that answered, or [`ProviderId::UNRESOLVED`] if that is unclear.
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: String,
        /// Whether the user chose the model, see [`ModelBinding::chosen_by_user`].
        model_chosen: bool,
        /// Parameters and system prompt of the answer, which the chat continues with. They are
        /// also used when `response` is empty and must be streamed.
        params: ModelParams,
        usage: Option<TokenUsage>,
        latency: Option<ResponseLatency>,
        /// Price of the reply, see [`crate::Message::pricing`].
        pricing: Option<ReplyPricing>,
        /// See [`Self::SendMessage`].
        preset_id: ActivePreset,
    },
    /// Executes an FTS5 full-text search across stored conversations, scoped
    /// to the originating window and monotonic per-window request sequence.
    SearchConversations {
        window_id: WindowId,
        request_seq: u64,
        query: String,
        limit: usize,
        /// Optional author role constraint applied before `limit` and `offset`.
        role: Option<Role>,
        /// When `true`, restrict results to messages containing code markers (`` ` ``).
        has_code: bool,
        /// Result ordering (`Relevance` with recency tiebreak, or `Newest`).
        sort: SearchSort,
        /// When `true`, collapse to one lead hit per conversation with `more_in_conversation`.
        group_by_conversation: bool,
        /// Zero-based row offset into the ranked result set.
        offset: usize,
        /// How archived conversations are handled (`Exclude`, `Include`, or `Only`).
        archived: SearchArchivedScope,
        /// Optional tag filter applied before `limit` and `offset`.
        tag: Option<String>,
        /// Optional folder filter applied recursively over nested folder subtrees.
        folder_id: Option<FolderId>,
    },
    /// Loads additional matching hits inside one conversation for a grouped Global Search row.
    SearchConversationHits {
        window_id: WindowId,
        request_seq: u64,
        group_seq: u64,
        query: String,
        conversation_id: ConversationId,
        limit: usize,
        offset: usize,
        role: Option<Role>,
        has_code: bool,
        sort: SearchSort,
        /// Archived scope carried from the parent grouped search.
        archived: SearchArchivedScope,
        /// Tag filter carried from the parent grouped search.
        tag: Option<String>,
        /// Folder filter carried from the parent grouped search.
        folder_id: Option<FolderId>,
    },
    /// Keeps the unsent composer contents a window shows for a chat. `None` stands for the
    /// composer while no chat is open.
    ///
    /// The engine keeps the contents of every window apart, so two windows on the same chat never
    /// overwrite each other. A draft that is empty in all of them is deleted.
    SaveComposerDraft {
        window_id: WindowId,
        conversation_id: Option<ConversationId>,
        text: String,
        /// `None` when they have not changed since this window's previous save, which spares
        /// copying large files after every pause in typing.
        attachments: Option<Vec<Attachment>>,
        /// Whether the contents include what the window's last [`AppCommand::LoadComposerDraft`]
        /// returned. If not, the engine keeps that part as well.
        includes_loaded: bool,
        /// The window no longer shows this chat, so the next one that opens it gets the draft.
        closing: bool,
    },
    /// Asks for the stored draft of a chat the window now shows. The answer is
    /// [`CoreEvent::ComposerDraftLoaded`]. While the window shows the chat, others that ask get
    /// an empty draft, so the same text is never in two composers.
    LoadComposerDraft {
        window_id: WindowId,
        conversation_id: Option<ConversationId>,
        request_seq: u64,
        /// Also moves the draft written while no chat was open into this new chat.
        take_new_chat_draft: bool,
    },
    /// Adds a file to the draft of a chat that the window no longer shows. The next window that
    /// opens the chat gets it.
    AddDraftAttachment {
        conversation_id: Option<ConversationId>,
        attachment: Attachment,
    },
    /// Loads and selects a conversation tree for display.
    SelectConversation { conversation_id: ConversationId },
    /// Creates a new empty conversation.
    CreateConversation {
        title: Option<String>,
        folder_id: Option<FolderId>,
        preset_id: Option<PresetId>,
        /// Optional per-request correlation token echoed in
        /// [`CoreEvent::ConversationCreated`] or [`CoreEvent::ConversationCreateFailed`].
        request_id: Option<u64>,
    },
    /// Binds a conversation to a preset, model, and parameters so reopening it
    /// continues with the same persona and model.
    SetConversationSelection {
        conversation_id: ConversationId,
        preset_id: Option<PresetId>,
        model: ModelBinding,
        params: ModelParams,
    },
    /// Creates a conversation and sends its first message.
    ///
    /// This is one command, so that the message does not wait in the window until
    /// the conversation exists. It is saved in a second step after the conversation.
    /// When quitting, that step starts only within the engine's drain time (2
    /// seconds), so a database that stays busy for longer still loses the message.
    StartConversation {
        /// Per-request correlation token, as in [`Self::CreateConversation`].
        request_id: Option<u64>,
        /// Allocated by the initiating window.
        conversation_id: ConversationId,
        title: Option<String>,
        /// Folder whose instructions and preset the chat gets.
        folder_id: Option<FolderId>,
        /// Model and parameters that the chat continues with. The message itself can go to
        /// another model, see `model_id`.
        selection: Option<(ModelBinding, ModelParams)>,
        /// See [`Self::SendMessage`].
        preset_id: ActivePreset,
        content: String,
        attachments: Vec<Attachment>,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: String,
        params: ModelParams,
        use_knowledge: bool,
        /// Knowledge folder choices made in the blank chat, saved before the message is sent.
        knowledge_overrides: HashMap<String, bool>,
    },
    /// Renames a conversation.
    RenameConversation {
        conversation_id: ConversationId,
        title: String,
    },
    /// Permanently deletes a conversation and all of its branches.
    DeleteConversation { conversation_id: ConversationId },
    /// Counts the branches of a conversation without loading it, so the delete confirmation can
    /// say what would be lost. Answered by [`CoreEvent::ConversationBranchesCounted`].
    CountConversationBranches { conversation_id: ConversationId },
    /// Pins or unpins a conversation at the top of the sidebar.
    PinConversation {
        conversation_id: ConversationId,
        pinned: bool,
    },
    /// Archives or unarchives a conversation so it is hidden from the default sidebar and search.
    ArchiveConversation {
        conversation_id: ConversationId,
        archived: bool,
    },
    /// Adds a normalized tag to a conversation.
    AddConversationTag {
        conversation_id: ConversationId,
        tag: String,
    },
    /// Removes a normalized tag from a conversation.
    RemoveConversationTag {
        conversation_id: ConversationId,
        tag: String,
    },
    /// Moves multiple conversations into a folder (or `None` to unfile) in one transaction.
    BulkMoveConversationsToFolder {
        conversation_ids: Vec<ConversationId>,
        folder_id: Option<FolderId>,
    },
    /// Pins or unpins multiple conversations in one transaction.
    BulkPinConversations {
        conversation_ids: Vec<ConversationId>,
        pinned: bool,
    },
    /// Archives or unarchives multiple conversations in one transaction.
    BulkArchiveConversations {
        conversation_ids: Vec<ConversationId>,
        archived: bool,
    },
    /// Permanently deletes multiple conversations and all of their branches.
    BulkDeleteConversations {
        conversation_ids: Vec<ConversationId>,
    },
    /// Exports multiple conversations to files in the default export directory.
    BulkExportConversations {
        conversation_ids: Vec<ConversationId>,
        format: ExportFormat,
    },
    /// Creates a sidebar folder.
    CreateFolder { name: String },
    /// Renames a sidebar folder.
    RenameFolder { folder_id: FolderId, name: String },
    /// Reorders sidebar folders in one transaction (`sort_order = 0, 1, 2, ...`).
    ReorderFolders { ordered_ids: Vec<FolderId> },
    /// Moves a folder under `parent_id` (or `None` for top level), checking cycles and depth.
    MoveFolder {
        folder_id: FolderId,
        parent_id: Option<FolderId>,
    },
    /// Saves the instructions and default preset that a folder gives to its chats.
    ///
    /// Chats already in the folder keep the copy they have. Nothing is saved if the folder
    /// no longer has the settings in `loaded`, so that windows do not overwrite each other.
    /// Always answered by [`CoreEvent::FolderSaveFinished`].
    SaveFolderSetup {
        window_id: WindowId,
        request_id: u64,
        folder_id: FolderId,
        /// The settings from which the user started editing.
        loaded: FolderSettings,
        settings: FolderSettings,
    },
    /// Deletes a sidebar folder, leaving its conversations unfiled. They keep the
    /// instructions and preset they had from it.
    DeleteFolder { folder_id: FolderId },
    /// Moves a conversation into a folder (or `None` to unfile it).
    ///
    /// From the next reply on, the chat uses the new folder's instructions and default
    /// preset instead of the old ones. Moving it into the folder it is already in
    /// refreshes its copy.
    MoveConversationToFolder {
        conversation_id: ConversationId,
        folder_id: Option<FolderId>,
    },
    /// Starts using the folder instructions and preset that came with an imported chat.
    ///
    /// Refused if they no longer are what the user was `shown`.
    AcceptImportedFolderSetup {
        conversation_id: ConversationId,
        shown: ImportedSetupOffer,
    },
    /// Moves to a sibling branch relative to `message_id` (`-1` previous, `+1` next).
    SwitchBranch {
        conversation_id: ConversationId,
        message_id: MessageId,
        delta: isize,
    },
    /// Activates the branch containing `message_id` directly (e.g. from the inspector tree map).
    SelectBranchNode {
        conversation_id: ConversationId,
        message_id: MessageId,
    },
    /// Brings `message_id` onto the active path so it can be shown (e.g. an opened search hit).
    ///
    /// Like [`AppCommand::SelectBranchNode`], this keeps a streaming reply running. Unlike it,
    /// this leaves the active leaf alone when `message_id` is already on the active path, and
    /// gives way to a newer selection.
    RevealMessage {
        conversation_id: ConversationId,
        message_id: MessageId,
    },
    /// Permanently deletes a message together with every reply below it on all branches.
    ///
    /// Refused with a warning notification while a response inside that subtree is streaming.
    /// Announced to every window with [`CoreEvent::MessageDeletePending`], and always answered
    /// with [`CoreEvent::MessageDeleted`] or [`CoreEvent::MessageDeleteFailed`].
    DeleteMessage {
        conversation_id: ConversationId,
        message_id: MessageId,
    },
    /// Forks a new conversation from the path ending at `pivot_message_id`.
    ForkConversation {
        conversation_id: ConversationId,
        pivot_message_id: MessageId,
        new_title: Option<String>,
    },
    /// Approves a pending MCP tool call for execution.
    ApproveToolCall {
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call_id: ToolCallId,
        /// When `true`, also grants server-scoped, schema-bound `Always allow`
        /// for this call's `(server_id, tool_name)`.
        always_allow: bool,
        /// [`crate::McpToolSpec::approval_binding`] of the tool as the user saw it.
        /// Required when `always_allow` is `true`, and ignored otherwise; a grant
        /// is refused if it is missing or no longer matches the live tool.
        shown_definition: Option<serde_json::Value>,
    },
    /// Denies a pending MCP tool call with a user-provided reason.
    DenyToolCall {
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call_id: ToolCallId,
        reason: String,
    },
    /// Answers an MCP server's pending request for user input.
    RespondToElicitation {
        elicitation_id: ElicitationId,
        response: ElicitationResponse,
    },
    /// Tells the engine that a window shows this request, so that its time to
    /// answer starts.
    ElicitationShown { elicitation_id: ElicitationId },
    /// Grants or revokes server-scoped `Always allow` permission for `(server_id, tool_name)`.
    SetToolAlwaysAllow {
        server_id: String,
        tool_name: String,
        allowed: bool,
        /// [`crate::McpToolSpec::approval_binding`] of the tool as the user saw it.
        /// A grant is refused without it, or if the tool has changed since, so
        /// nobody allows a definition that was not on screen. Ignored when revoking.
        shown_definition: Option<serde_json::Value>,
    },
    /// Revokes every `Always allow` grant of one MCP server, keeping the server
    /// and its stored secrets.
    RevokeServerAlwaysAllow { server_id: String },
    /// Fetches the latest available models from a provider.
    RefreshModels {
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
    },
    /// Asks a local server to free the memory of `model_id`, or of every loaded model.
    UnloadLocalModels {
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: Option<String>,
    },
    /// Lists the models installed on a local runtime, with size and whether they are loaded.
    ListLocalModels { provider_id: ProviderId },
    /// Downloads a model to a local runtime. Only one download runs per provider.
    PullLocalModel {
        provider_id: ProviderId,
        /// Address that the user saw. The engine refuses if the provider has another one by now.
        base_url: String,
        model: String,
    },
    /// Stops the provider's download, or stops following it if only the runtime's own app
    /// can stop it (LM Studio).
    StopLocalModelPull { provider_id: ProviderId },
    /// Deletes an installed model from a local runtime. The UI asks the user first.
    DeleteLocalModel {
        provider_id: ProviderId,
        /// Address that the user was asked about, checked like that of a download.
        base_url: String,
        model: String,
    },
    /// Persists updated provider configuration metadata (never contains API keys).
    SaveProviderConfig { config: ProviderConfig },
    /// Deletes a configured provider entry by ID (leaves OS keychain untouched).
    DeleteProviderConfig { provider_id: ProviderId },
    /// Installs a built-in provider preset (e.g. `"groq"`, `"deepseek"`, `"together"`).
    InstallProviderPreset { preset_id: String },
    /// Stores an API key in the OS keychain (`SecretKey` redacts itself in Debug/Display).
    SaveApiKey {
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        account: String,
        api_key: SecretKey,
    },
    /// Removes an API key from the OS keychain.
    DeleteApiKey {
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        account: String,
    },
    /// Stores a web search backend API key in the secret store (OS keychain, or memory for this session when it is unavailable).
    SaveWebSearchKey {
        backend: WebSearchBackend,
        api_key: SecretKey,
    },
    /// Removes a web search backend API key from the OS keychain.
    DeleteWebSearchKey { backend: WebSearchBackend },
    /// Exports a conversation to Markdown, JSON, or HTML on disk.
    ///
    /// Never replaces an existing file: if the name is taken, the export gets a numbered
    /// name such as `name (2).md`.
    ExportConversation {
        conversation_id: ConversationId,
        format: ExportFormat,
        destination_path: String,
    },
    /// Looks at once whether a file exists at the path that a save dialog just returned.
    ///
    /// Answered by [`CoreEvent::SaveDestinationChecked`]. Send it as soon as the dialog closes,
    /// because its answer is about the file that exists then, not when the save starts.
    CheckSaveDestination {
        window_id: WindowId,
        /// Returned unchanged, so that the window can tell its dialogs apart.
        request_id: u64,
        destination: PathBuf,
    },
    /// Exports a conversation to the exact file that the user chose in a save dialog.
    ///
    /// This is the only export that may replace an existing file, and only the one that
    /// `permission` names. If another file is there, nothing is written and the engine answers
    /// with [`CoreEvent::ExportNeedsReplaceConfirmation`].
    ///
    /// The path is not text: trimming it or converting it to a `String` could name another
    /// existing file that the dialog never asked about.
    ExportConversationToConfirmedPath {
        /// The window that gets the question, if there is one.
        window_id: WindowId,
        conversation_id: ConversationId,
        format: ExportFormat,
        destination: PathBuf,
        permission: SavePermission,
    },
    /// Counts what an HTML export with `options` would redact, without writing a file.
    ///
    /// Answered by [`CoreEvent::HtmlExportReported`].
    CountHtmlExportRedactions {
        conversation_id: ConversationId,
        options: HtmlExportOptions,
    },
    /// Writes the whole library to the file that the user chose in a save dialog.
    ///
    /// Replaces only the file that `permission` names. The engine answers this command and
    /// the next two with [`CoreEvent::LibraryTransferUpdated`], and runs one at a time.
    ExportLibrary {
        window_id: WindowId,
        destination: PathBuf,
        permission: SavePermission,
    },
    /// Reads a library file and reports what an import would do, without changing anything.
    PreviewLibraryImport {
        window_id: WindowId,
        source: PathBuf,
    },
    /// Imports the library file that a preview has read. Works in short steps, so that other
    /// changes wait only for a moment.
    ImportLibrary {
        window_id: WindowId,
        source: PathBuf,
        /// The file from the preview. Any other file is refused.
        file: FileIdentity,
        choices: LibraryImportChoices,
    },
    /// Stops the running library export, preview or import. Nothing is kept of an export. An
    /// import keeps what it has added, and importing the file again adds the rest.
    StopLibraryTransfer,
    /// Exports an artifact revision's raw content to a file on disk off the UI thread.
    ///
    /// Never replaces an existing file: a taken name gets a number instead.
    ExportArtifact { filename: String, content: String },
    /// Writes a sandboxed HTML artifact preview to a private temp file (`0o600` on Unix)
    /// with a strict CSP meta tag and `<meta http-equiv="refresh">` neutralized,
    /// then opens it in the system default browser.
    ///
    /// When `allow_scripts` is `false` (the safe default), the iframe uses `sandbox=""`
    /// with scripts disabled. When `allow_scripts` is `true` (explicit user opt-in),
    /// `sandbox="allow-scripts"` and `script-src 'unsafe-inline'` are enabled.
    PreviewArtifact {
        revision: ArtifactRevision,
        allow_scripts: bool,
    },
    /// Saves a generated image to the export folder off the UI thread.
    SaveImage { attachment: Box<Attachment> },
    /// Fetches raw attachment bytes from content-addressed blob storage for on-demand UI preview.
    LoadAttachmentBlob { sha256: String },
    /// Writes a checked copy of the whole database into the export folder.
    ///
    /// Never replaces an existing file.
    BackupDatabase,
    /// Checks a database backup and prepares it to replace the database at the next start.
    ///
    /// Send this only after the user confirmed it.
    PrepareDatabaseRestore { source_path: String },
    /// Gives up a restore that waits for the next start.
    CancelDatabaseRestore,
    /// Explicitly compacts the local database (including legacy non-`auto_vacuum`
    /// databases exceeding 256 MiB) with free-space verification and cancellation.
    CompactDatabase,
    /// Requests cooperative cancellation of an in-flight [`Self::CompactDatabase`].
    CancelDatabaseCompaction,
    /// Runs a non-destructive attachment-blob consistency audit, link rebuild,
    /// and orphan blob GC pass without running full salvage.
    RunAttachmentBlobGc,
    /// Exports usage per day, provider, and model for `period` to a CSV file in the default
    /// export folder. Never replaces an existing file.
    ExportUsageCsv { period: CostPeriod },
    /// Imports a ChatGPT `conversations.json` archive into the local SQLite database.
    ImportChatGpt { source_path: String },
    /// Auto-detects and imports any supported 8-format chat archive.
    ImportAuto {
        source_path: String,
        /// When set (from `shale://import` or Open With inspection), refuses to import
        /// if the opened file no longer matches the inspected file identity.
        expected_file: Option<FileIdentity>,
    },
    /// Imports MCP servers and/or provider configs from an external app/IDE JSON file.
    ImportExternalConfig {
        source_path: String,
        /// When set (from `shale://import` or Open With inspection), refuses to import
        /// if the opened file no longer matches the inspected file identity.
        expected_file: Option<FileIdentity>,
    },
    /// Imports an external app's config from its default location on this platform.
    ///
    /// The engine resolves the path because it depends on environment variables.
    ImportDefaultExternalConfig { app: ExternalAppKind },
    /// Concurrently probes local loopback inference runtimes (Ollama, LM Studio, vLLM, etc.).
    DiscoverLocalRuntimes,
    /// Registers and indexes a local folder into the offline knowledge base.
    AddKnowledgeFolder { path: String },
    /// Removes a registered knowledge folder and its indexed chunks.
    RemoveKnowledgeFolder { folder_id: String },
    /// Sets whether a knowledge folder is used by default, in every conversation
    /// without its own override.
    ToggleKnowledgeFolder { folder_id: String, enabled: bool },
    /// Turns a knowledge folder on or off for one conversation only.
    ///
    /// `Some` stores the choice even if it equals the stored default, because a
    /// default change the user already sees may still be waiting to be saved.
    /// `None` removes the choice, so the conversation follows the default.
    SetConversationKnowledgeFolder {
        conversation_id: ConversationId,
        folder_id: String,
        enabled: Option<bool>,
    },
    /// Records that the user closed the [`CoreEvent::KnowledgeDisclosureRequired`]
    /// notice, so it is not shown again.
    AcknowledgeKnowledgeDisclosure,
    /// Incrementally re-indexes an existing knowledge folder.
    ReindexKnowledgeFolder { folder_id: String },
    /// Indexes a folder that is marked as not reachable exactly as it is now: files that
    /// are not there lose their index, even if the folder is empty.
    IndexKnowledgeFolderAsIs { folder_id: String },
    /// Stops the queued or running index of a knowledge folder, keeping the
    /// files it already indexed.
    CancelKnowledgeIndex { folder_id: String },
    /// Opens a cited local knowledge file in the default application or a
    /// configured GUI editor at `line`, after validating root containment.
    OpenKnowledgeSource {
        folder_id: String,
        relative_path: String,
        line: usize,
    },
    /// Reveals a cited local knowledge file in the system file manager, after
    /// validating root containment.
    RevealKnowledgeSource {
        folder_id: String,
        relative_path: String,
    },
    /// Sends one test request to a semantic embeddings endpoint and reports the
    /// vector dimensions or the error via [`CoreEvent::Notification`].
    TestKnowledgeEmbeddings { config: KnowledgeEmbeddingConfig },
    /// Ingests local files (text, code, Markdown, PDF, images) off-thread, emitting
    /// [`CoreEvent::ContextAttachmentReady`] or [`CoreEvent::ContextAttachmentFailed`]
    /// scoped to the originating window. The engine returns `target` with each file, so that
    /// the file reaches the chat it was chosen for. A folder is only inspected and
    /// proposed through [`CoreEvent::KnowledgeFolderProposed`]; it is registered
    /// and indexed only by a later [`AppCommand::AddKnowledgeFolder`].
    AttachFiles {
        target: ComposerTarget,
        paths: Vec<String>,
    },
    /// Fetches and extracts readable text from a public URL off-thread with SSRF
    /// validation and a 512 KiB cap, emitting [`CoreEvent::ContextAttachmentReady`] or
    /// [`CoreEvent::ContextAttachmentFailed`] scoped to the originating window.
    FetchUrlContext { window_id: WindowId, url: String },
    /// Queries indexed local knowledge folders live for `@knowledge` composer autocomplete.
    SearchKnowledgePreview {
        query: String,
        folder_ids: Vec<String>,
        limit: usize,
    },
    /// Lists indexed files across local knowledge folders for `@file` composer autocomplete.
    ListIndexedFiles { query: String, limit: usize },
    /// Runs an explicit, manual opt-in check for newer Shale releases.
    CheckForUpdates,
    /// Downloads a platform installer from a verified release, verifies its SHA-256
    /// digest against `expected_sha256`, deletes any partial file on mismatch or
    /// cancellation, and saves it atomically without overwriting existing files.
    DownloadVerifiedUpdate {
        version: String,
        asset_name: String,
        asset_url: String,
        expected_sha256: String,
    },
    /// Cancels an in-flight update download and deletes any partial `.part` file.
    CancelUpdateDownload,
    /// Reveals the last SHA-256 verified update installer downloaded during this
    /// session in the system file manager.
    RevealVerifiedUpdate { file_path: String },
    /// Persists user workspace preferences under `ui.preferences.v1`.
    ///
    /// `preferences.voice` is ignored: a window can hold an outdated copy, and
    /// that must not decide where audio goes. Use [`Self::SaveVoiceSettings`].
    ///
    /// Only the fields that differ from `base`, the preferences the sender last
    /// loaded or saved, are written. Without a `base` all of them are.
    SavePreferences {
        preferences: AppPreferences,
        base: Option<Box<AppPreferences>>,
    },
    /// Persists one preference without touching the others. Answered by
    /// [`CoreEvent::PreferencesLoaded`], or by [`CoreEvent::PreferenceChangeFailed`].
    ChangePreference { change: PreferenceChange },
    /// Records that the user dismissed the startup notice `id`, so that it is not
    /// shown again.
    AcknowledgeStartupNotice { id: String },
    /// Saves only what changed from each of `states` to the next, on top of the stored
    /// preferences. Sent by a window that has not received them yet: its other settings are
    /// defaults, which [`Self::SavePreferences`] would write over the stored ones.
    ///
    /// Starts with the defaults and holds every change made since, because the engine may have
    /// refused the earlier ones. Applying a change a second time does no harm.
    SavePreferenceChanges { states: Vec<AppPreferences> },
    /// Chooses and persists the dictation and read-aloud settings. Until they are
    /// stored, nothing is sent to any voice endpoint.
    SaveVoiceSettings { voice: VoiceConfig },
    /// Activates an assistant preset for the current workspace context.
    SelectPreset { preset_id: PresetId },
    /// Creates or updates a custom assistant preset.
    SavePreset { preset: AssistantPreset },
    /// Deletes an assistant preset by ID.
    DeletePreset { preset_id: PresetId },
    /// Creates or updates a reusable `/` slash-command prompt template.
    SavePromptTemplate { template: PromptTemplate },
    /// Deletes a reusable prompt template by command or slug (e.g. `"/review"` or `"review"`).
    DeletePromptTemplate { command: String },
    /// Adds back the built-in prompt templates that were deleted, leaving all others unchanged.
    RestoreBuiltinPromptTemplates,
    /// Increments the persisted usage counter for a prompt template.
    RecordPromptTemplateUse { command: String },
    /// Imports prompt templates from a versioned JSON payload.
    ImportPromptTemplates {
        json: String,
        mode: PromptImportMode,
    },
    /// Saves or updates an MCP server definition.
    SaveMcpServer { config: McpServerConfig },
    /// Toggles an MCP server's enabled state without round-tripping credentials.
    SetMcpServerEnabled { server_id: String, enabled: bool },
    /// Pauses every enabled MCP server, or brings back exactly the paused ones.
    ///
    /// The engine stores which servers it paused, so this works after a restart and
    /// from any window. It never enables a server that the user switched off.
    SetMcpServersPaused { paused: bool },
    /// Removes an MCP server definition.
    DeleteMcpServer { server_id: String },
    /// Expands a prompt offered by an MCP server, emitting
    /// [`CoreEvent::McpContextReady`] or [`CoreEvent::McpContextFailed`].
    GetMcpPrompt {
        request_id: McpRequestId,
        server_id: String,
        name: String,
        arguments: BTreeMap<String, String>,
    },
    /// Reads a resource from an MCP server, emitting
    /// [`CoreEvent::McpContextReady`] or [`CoreEvent::McpContextFailed`].
    ReadMcpResource {
        request_id: McpRequestId,
        server_id: String,
        uri: String,
    },
    /// Asks an MCP server for argument suggestions, emitting
    /// [`CoreEvent::McpCompletionsReady`].
    CompleteMcpArgument {
        request_id: McpRequestId,
        server_id: String,
        reference: McpCompletionRef,
        argument_name: String,
        value: String,
        /// Other arguments that already have a value.
        context: BTreeMap<String, String>,
    },
    /// Starts an OAuth sign-in for a remote MCP server in the system browser.
    SignInMcpServer { server_id: String },
    /// Cancels a sign-in in progress, or else deletes the server's OAuth tokens.
    SignOutMcpServer { server_id: String },
    /// Sets or clears the pre-registered OAuth client ID of a remote MCP server.
    SetMcpOAuthClientId {
        server_id: String,
        client_id: Option<String>,
    },
    /// Parses and imports a Zed theme JSON document.
    ImportZedTheme { json: String },
    /// Requests a refreshed workspace cost analytics summary for the given period.
    RequestCostSummary { period: CostPeriod },
    /// Requests rebinding the system-wide Quick Ask global shortcut.
    RebindGlobalShortcut { shortcut: String },
    /// Requests re-probing the native global hotkey backend / XDG portal.
    RefreshGlobalHotkeyStatus,
    /// Re-emits current conversations, folders, preferences, and presets to hydrate a newly opened window.
    SyncWindowState,
    /// Drops queued and running work that only served `window_id`, which has closed.
    WindowClosed { window_id: WindowId },
    /// Non-destructively summarizes and compacts the active conversation branch into
    /// a clean continuation branch (preserving 100% of original messages in SQLite).
    ///
    /// Fails with [`CoreEvent::BranchCompactionFailed`] while the conversation has a reply in
    /// progress. Turns submitted while compaction runs start once it has finished, failed or
    /// been stopped, and branch switches requested after such a turn wait with it. Other
    /// commands are not delayed.
    CompactBranch {
        conversation_id: ConversationId,
        pivot_message_id: Option<MessageId>,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: String,
        params: ModelParams,
    },
    /// Regenerates a concise semantic title for a conversation from its first turns.
    RegenerateTitle {
        conversation_id: ConversationId,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: String,
        /// See [`ModelParams::local_only`].
        local_only: bool,
    },
    /// Sets what the models of one provider card cost, or removes that price with `None`.
    /// Applies to later replies only, and only while the card points to `base_url`.
    SetProviderPrice {
        provider_id: ProviderId,
        base_url: String,
        rates: Option<ModelPricing>,
    },
    /// Updates the monthly spend guardrail budget and optional warning/confirmation rules.
    UpdateMonthlyBudget {
        monthly_budget_usd: f64,
        warning_pct: Option<f64>,
        confirm_over_budget: Option<bool>,
    },
    /// Opens the microphone on a background thread. Refused while another
    /// dictation is running or waits for the user, in this window or another.
    StartDictation {
        session_id: VoiceSessionId,
        /// The active preset is local only, so hosted endpoints are refused.
        local_network_only: bool,
    },
    /// Ends recording and transcribes what was captured, or answers
    /// [`DictationStatus::Interrupted`] with "go on".
    StopDictation {
        session_id: VoiceSessionId,
        /// As in [`Self::StartDictation`]. Sent again because the preset can
        /// change during a recording.
        local_network_only: bool,
    },
    /// Discards a dictation without producing text.
    CancelDictation { session_id: VoiceSessionId },
    /// Speaks a message with the configured speech engine, replacing any message
    /// already being read.
    ReadAloud {
        session_id: VoiceSessionId,
        message_id: MessageId,
        /// Message body as Markdown.
        content: String,
        /// The active preset is local only, so hosted endpoints are refused.
        local_network_only: bool,
    },
    /// Stops reading aloud. Ignored when `session_id` is no longer playing.
    StopReadAloud { session_id: VoiceSessionId },
    /// Lists the audio models an OpenAI-compatible endpoint offers.
    ListAudioModels {
        endpoint_url: String,
        capability: AudioCapability,
    },
    /// Turns on encrypted sync through a user-owned folder, or repeats the
    /// passphrase when the key is missing from the OS keychain.
    EnableSync {
        folder_path: String,
        passphrase: SecretKey,
    },
    /// Turns sync off and removes the key. Local data and the folder are kept.
    DisableSync,
    /// Runs one sync now. Ignored while sync is off.
    SyncNow,
    /// Checks cheaply (via `PRAGMA data_version`) whether another process
    /// migrated the database to a newer schema version while Shale was running.
    CheckDatabaseSchema,
    /// Parses and routes a `shale://` or `file://` URL off the UI thread.
    ///
    /// Never auto-sends prompts, auto-imports files, or auto-installs MCP servers.
    OpenUrl { url: String },
    /// Validates and sniffs a local file for safe import preview without modifying storage.
    ImportFile { path: String },
    /// Binds an initially windowless `shale://mcp/install` proposal to the window
    /// that queued its confirmation dialog, so closing that window releases transient secrets.
    ClaimMcpInstall {
        proposal_id: String,
        window_id: WindowId,
    },
    /// Confirms a previously proposed `shale://mcp/install` server (always stored disabled).
    ConfirmMcpInstall { proposal_id: String },
    /// Dismisses a previously proposed `shale://mcp/install` server and drops any transient secrets.
    CancelMcpInstall { proposal_id: String },
    /// Loads the redacted, bounded provider request snapshot captured for `message_id`.
    /// Answers only `window_id` with [`CoreEvent::MessageRequestLoaded`].
    LoadMessageRequest {
        window_id: WindowId,
        request_seq: u64,
        conversation_id: ConversationId,
        message_id: MessageId,
    },
}

impl AppCommand {
    /// Whether issuing this command supersedes the issuing window's in-flight
    /// [`AppCommand::SelectConversation`].
    ///
    /// Shared by the engine (which drops the superseded load) and the UI (which
    /// forgets the conversation it was waiting for) so the two cannot disagree.
    /// Never applies across windows: one window's command must not cancel
    /// another window's selection.
    #[must_use]
    pub const fn supersedes_selection(&self) -> bool {
        matches!(
            self,
            Self::SelectConversation { .. }
                | Self::CreateConversation { .. }
                | Self::StartConversation { .. }
                | Self::EditAndBranch { .. }
                | Self::Regenerate { .. }
                | Self::SwitchBranch { .. }
                | Self::SelectBranchNode { .. }
                | Self::RevealMessage { .. }
                | Self::ForkConversation { .. }
                | Self::PromoteQuickAsk { .. }
        )
    }
}
