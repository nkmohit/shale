//! Bidirectional command and event protocol decoupling `shale-ui` from I/O engines.
//!
//! The UI sends [`AppCommand`] messages to the background engine and renders state
//! updates driven exclusively by incoming [`CoreEvent`] notifications.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::analytics::{CostSummary, SearchHit};
use crate::arena::ArenaSession;
use crate::ids::{ArenaSessionId, ConversationId, FolderId, MessageId, PresetId, ToolCallId};
use crate::mcp::{McpServerConfig, McpServerStatus, McpToolSpec, ToolCallRecord};
use crate::preset::AssistantPreset;
use crate::provider::{
    ModelInfo, ModelParams, ProviderConfig, ProviderKind, ResponseLatency, SecretKey, TokenUsage,
};
use crate::theme::ShaleThemeTokens;
use crate::tree::{Attachment, Conversation, ConversationTree, Folder, Message, MessageStatus};

/// Supported conversation export file formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    Markdown,
    Json,
}

/// Severity level for transient UI toast notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationLevel {
    Info,
    Success,
    Warning,
    Error,
}

/// Lightweight conversation list item rendered in the sidebar without loading
/// full message bodies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationSummary {
    pub id: ConversationId,
    pub title: String,
    pub folder_id: Option<FolderId>,
    pub pinned: bool,
    pub preset_id: Option<PresetId>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub message_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// Model target specification for one column of an arena comparison request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArenaTarget {
    pub provider_kind: ProviderKind,
    pub model_id: String,
    pub params: ModelParams,
}

/// Commands emitted by the UI thread and handled asynchronously off-thread.
#[derive(Debug, Clone)]
pub enum AppCommand {
    /// Appends a user message and initiates streaming assistant generation.
    SendMessage {
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        content: String,
        attachments: Vec<Attachment>,
        provider: ProviderKind,
        model_id: String,
        params: ModelParams,
    },
    /// Edits an existing message non-destructively on a new branch and streams a response.
    EditAndBranch {
        conversation_id: ConversationId,
        target_message_id: MessageId,
        new_content: String,
        attachments: Vec<Attachment>,
        provider: ProviderKind,
        model_id: String,
        params: ModelParams,
    },
    /// Regenerates an assistant turn as a new sibling branch under the same user prompt.
    Regenerate {
        conversation_id: ConversationId,
        assistant_message_id: MessageId,
        provider: ProviderKind,
        model_id: String,
        params: ModelParams,
    },
    /// Cancels an active generation stream.
    StopGeneration {
        conversation_id: ConversationId,
        message_id: Option<MessageId>,
    },
    /// Runs up to 4 models side-by-side on the same prompt.
    RunArena {
        prompt: String,
        targets: Vec<ArenaTarget>,
    },
    /// Records the user's preferred column in an arena session.
    PickArenaWinner {
        session_id: ArenaSessionId,
        column_index: usize,
    },
    /// Promotes a Quick Ask exchange into a full persisted conversation.
    PromoteQuickAsk {
        prompt: String,
        response: String,
        provider: ProviderKind,
        model_id: String,
    },
    /// Executes an FTS5 full-text search across stored conversations.
    SearchConversations { query: String, limit: usize },
    /// Loads and selects a conversation tree for display.
    SelectConversation { conversation_id: ConversationId },
    /// Creates a new empty conversation.
    CreateConversation {
        title: Option<String>,
        folder_id: Option<FolderId>,
        preset_id: Option<PresetId>,
    },
    /// Renames a conversation.
    RenameConversation {
        conversation_id: ConversationId,
        title: String,
    },
    /// Permanently deletes a conversation and all of its branches.
    DeleteConversation { conversation_id: ConversationId },
    /// Pins or unpins a conversation at the top of the sidebar.
    PinConversation {
        conversation_id: ConversationId,
        pinned: bool,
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
    },
    /// Denies a pending MCP tool call with a user-provided reason.
    DenyToolCall {
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call_id: ToolCallId,
        reason: String,
    },
    /// Fetches the latest available models from a provider.
    RefreshModels { provider: ProviderKind },
    /// Persists updated provider configuration metadata (never contains API keys).
    SaveProviderConfig { config: ProviderConfig },
    /// Stores an API key in the OS keychain (`SecretKey` redacts itself in Debug/Display).
    SaveApiKey {
        provider: ProviderKind,
        account: String,
        api_key: SecretKey,
    },
    /// Removes an API key from the OS keychain.
    DeleteApiKey {
        provider: ProviderKind,
        account: String,
    },
    /// Exports a conversation to Markdown or JSON on disk.
    ExportConversation {
        conversation_id: ConversationId,
        format: ExportFormat,
        destination_path: String,
    },
    /// Imports a ChatGPT `conversations.json` archive into the local SQLite database.
    ImportChatGpt { source_path: String },
    /// Activates an assistant preset for the current workspace context.
    SelectPreset { preset_id: PresetId },
    /// Creates or updates a custom assistant preset.
    SavePreset { preset: AssistantPreset },
    /// Saves or updates an MCP server definition.
    SaveMcpServer { config: McpServerConfig },
    /// Removes an MCP server definition.
    DeleteMcpServer { server_id: String },
    /// Parses and imports a Zed theme JSON document.
    ImportZedTheme { json: String },
    /// Requests a refreshed workspace cost analytics summary.
    RequestCostSummary,
}

/// Events emitted by the background engine and consumed by the UI thread.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CoreEvent {
    /// Initial or refreshed list of sidebar conversations and folders.
    ConversationsLoaded {
        conversations: Vec<ConversationSummary>,
        folders: Vec<Folder>,
    },
    /// Full conversation tree loaded in response to selection or creation.
    ConversationLoaded { tree: Box<ConversationTree> },
    /// Conversation metadata (title, pin state, active leaf, timestamp) changed.
    ConversationUpdated { conversation: Conversation },
    /// A conversation was removed from storage.
    ConversationDeleted { conversation_id: ConversationId },
    /// A new message node was inserted into the active or background conversation.
    MessageAdded {
        conversation_id: ConversationId,
        message: Box<Message>,
    },
    /// Incremental streamed text and/or reasoning chunk for an assistant message.
    StreamDelta {
        conversation_id: ConversationId,
        message_id: MessageId,
        text_delta: String,
        reasoning_delta: Option<String>,
    },
    /// Streaming finished (completed or cancelled) with final metrics.
    StreamFinished {
        conversation_id: ConversationId,
        message_id: MessageId,
        usage: Option<TokenUsage>,
        latency: Option<ResponseLatency>,
        status: MessageStatus,
    },
    /// Streaming failed with an actionable, secret-free error message.
    StreamError {
        conversation_id: ConversationId,
        message_id: MessageId,
        error: String,
    },
    /// A new multi-model arena session has started.
    ArenaStarted { session: Box<ArenaSession> },
    /// Incremental streamed delta for one column in an arena session.
    ArenaDelta {
        session_id: ArenaSessionId,
        column_index: usize,
        text_delta: String,
        reasoning_delta: Option<String>,
    },
    /// One column of an arena session finished streaming.
    ArenaColumnFinished {
        session_id: ArenaSessionId,
        column_index: usize,
        usage: Option<TokenUsage>,
        latency: Option<ResponseLatency>,
        cost_usd: Option<f64>,
        status: MessageStatus,
    },
    /// Arena winner recorded.
    ArenaWinnerPicked {
        session_id: ArenaSessionId,
        column_index: usize,
    },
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
    McpServersUpdated {
        servers: Vec<(McpServerConfig, McpServerStatus)>,
        tools: Vec<McpToolSpec>,
    },
    /// Full-text search hits returned along with server-side query latency.
    SearchResults {
        query: String,
        hits: Vec<SearchHit>,
        elapsed_ms: u64,
    },
    /// Available model catalog updated for a provider.
    ModelsUpdated {
        provider: ProviderKind,
        models: Vec<ModelInfo>,
    },
    /// Configured providers and which providers have a saved keychain credential.
    ProvidersUpdated {
        providers: Vec<ProviderConfig>,
        configured_keys: Vec<ProviderKind>,
    },
    /// Assistant presets updated.
    PresetsUpdated {
        presets: Vec<AssistantPreset>,
        active_preset_id: Option<PresetId>,
    },
    /// Refreshed cost and token analytics summary.
    CostSummaryUpdated { summary: CostSummary },
    /// Successfully parsed Zed themes ready to apply in the UI.
    ThemesImported { themes: Vec<ShaleThemeTokens> },
    /// User-facing status toast notification.
    Notification {
        level: NotificationLevel,
        title: String,
        message: String,
    },
}
