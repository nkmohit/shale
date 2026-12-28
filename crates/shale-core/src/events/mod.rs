//! Bidirectional command and event protocol decoupling `shale-ui` from I/O engines.
//!
//! The UI sends [`AppCommand`] messages to the background engine and renders state
//! updates driven exclusively by incoming [`CoreEvent`] notifications.

mod command;
mod core_event;
mod knowledge;
mod preferences;
#[cfg(test)]
mod tests;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::html_export::HtmlExportOptions;
use crate::ids::{
    ArenaSessionId, AttachmentId, ConversationId, FolderId, MessageId, PresetId, ProviderId,
};
use crate::image_tokens::ImageSize;
use crate::provider::{ModelInfo, ModelParams, ProviderKind};

pub use command::AppCommand;
pub use core_event::{CoreEvent, Notice, NoticeScope};
pub use knowledge::{
    ConversationKnowledgeOverride, KnowledgeCitation, KnowledgeFileStatus, KnowledgeFolderProposal,
    KnowledgeFolderSummary, KnowledgeIndexReport, KnowledgeIndexRun, KnowledgeIndexState,
    KnowledgePreviewHit, KnowledgeSkipReason, KnowledgeSkippedFile,
    is_safe_knowledge_relative_path,
};
pub use preferences::{
    AppPreferences, AutoContextMode, AutoTitleMode, DEFAULT_AUTO_COMPACT_THRESHOLD_PCT,
    DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT, DEFAULT_MAX_TOOL_ROUNDS,
    DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS, DEFAULT_SYSTEM_DARK_THEME, DEFAULT_SYSTEM_LIGHT_THEME,
    DecodedPreferences, KnowledgeEmbeddingConfig, MAX_AUTO_COMPACT_THRESHOLD_PCT,
    MAX_MAX_TOOL_ROUNDS, MAX_RESPONSE_HEADER_TIMEOUT_SECS, MIN_AUTO_COMPACT_THRESHOLD_PCT,
    MIN_MAX_TOOL_ROUNDS, MIN_RESPONSE_HEADER_TIMEOUT_SECS, NotificationDuration, PreferenceChange,
};

/// Supported conversation export file formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    Markdown,
    Json,
    /// One self-contained web page for people who do not have Shale.
    Html(HtmlExportOptions),
}

/// External desktop app or IDE configuration format supported for import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAppKind {
    ClaudeDesktop,
    Cursor,
    VsCode,
    Zed,
    Continue,
}

impl ExternalAppKind {
    /// Human-readable application name.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeDesktop => "Claude Desktop",
            Self::Cursor => "Cursor",
            Self::VsCode => "VS Code",
            Self::Zed => "Zed",
            Self::Continue => "Continue",
        }
    }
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

/// Composer keyboard send preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendMode {
    /// `Enter` sends, `Shift+Enter` inserts a newline.
    #[default]
    EnterSends,
    /// `Cmd/Ctrl+Enter` sends, `Enter` inserts a newline.
    ModEnterSends,
}

/// Whether conversation search covers every stored message.
///
/// After some updates, messages stored earlier have to be converted for the search
/// index in the background. Until that is done, a search can miss them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchIndexStatus {
    /// Every message can be found.
    #[default]
    Ready,
    /// Older messages are being converted. `percent` estimates how much is done.
    Updating { percent: u8 },
    /// Some messages are not converted yet, and this session does not continue.
    Paused,
}

/// Lifecycle state of the native global hotkey daemon surfaced to Settings UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlobalHotkeyState {
    #[default]
    Inactive,
    Active,
    Degraded,
    PermissionDenied,
    Error,
}

/// Diagnostic snapshot of the global hotkey backend and active Quick Ask binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalHotkeyStatus {
    pub state: GlobalHotkeyState,
    pub backend: String,
    pub shortcut: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portal_trigger_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_instructions: Option<String>,
}

impl Default for GlobalHotkeyStatus {
    fn default() -> Self {
        Self {
            state: GlobalHotkeyState::Inactive,
            backend: "Not initialized".into(),
            shortcut: DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.into(),
            portal_trigger_description: None,
            diagnostic: None,
            fallback_instructions: None,
        }
    }
}

/// Outcome of a manual opt-in release update check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdateCheckStatus {
    UpToDate {
        current_version: String,
    },
    UpdateAvailable {
        current_version: String,
        latest_version: String,
        tag: String,
        release_url: String,
        release_notes: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        asset_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        asset_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_sha256: Option<String>,
    },
    Error {
        message: String,
    },
}

/// Progress and outcome of downloading and SHA-256 verifying a release installer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdateDownloadStatus {
    /// Installer bytes are streaming to a private temporary `.part` file.
    Downloading {
        version: String,
        asset_name: String,
        downloaded_bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total_bytes: Option<u64>,
    },
    /// Download finished streaming and the SHA-256 digest is being verified.
    Verifying { version: String, asset_name: String },
    /// SHA-256 matched the signed manifest and the installer was saved atomically.
    Verified {
        version: String,
        asset_name: String,
        file_path: String,
        sha256: String,
    },
    /// Download was cancelled by the user and any partial file was removed.
    Cancelled { version: String, asset_name: String },
    /// Download or SHA-256 verification failed and any partial file was removed.
    Failed {
        version: String,
        asset_name: String,
        message: String,
    },
}

/// Summary of a local loopback inference runtime discovered on the host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredRuntimeSummary {
    pub preset_id: String,
    pub display_name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    pub online: bool,
    pub models: Vec<ModelInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_server: Option<String>,
}

/// Summary of a universal chat history import run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportSummary {
    pub format: String,
    pub conversations_imported: u64,
    pub messages_imported: u64,
    /// Existing conversations that gained messages from a newer Shale JSON export.
    #[serde(default)]
    pub merged_conversations: Vec<ConversationId>,
    /// Number of messages added to `merged_conversations`.
    #[serde(default)]
    pub messages_merged: u64,
    pub skipped: u64,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl ImportSummary {
    /// Why entries were skipped or changed, for display below the summary: the first
    /// few warnings, one per line, and how many more there are.
    #[must_use]
    pub fn details(&self) -> Option<String> {
        const MAX_SHOWN: usize = 4;
        const MAX_CHARS: usize = 240;
        if self.warnings.is_empty() {
            return None;
        }
        let mut lines: Vec<String> = self
            .warnings
            .iter()
            .take(MAX_SHOWN)
            .map(|warning| {
                // Some warnings quote the file, which can hold line breaks or long text.
                let line = warning.split_whitespace().collect::<Vec<_>>().join(" ");
                match line.char_indices().nth(MAX_CHARS) {
                    Some((end, _)) => format!("• {}…", &line[..end]),
                    None => format!("• {line}"),
                }
            })
            .collect();
        let hidden = self.warnings.len().saturating_sub(MAX_SHOWN);
        if hidden > 0 {
            lines.push(format!("• and {hidden} more"));
        }
        Some(lines.join("\n"))
    }
}

/// Indexed file entry from a local knowledge folder used for `@file` autocomplete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedFileEntry {
    pub folder_id: String,
    pub folder_name: String,
    pub relative_path: String,
    pub absolute_path: String,
    pub size_bytes: u64,
}

/// Lightweight conversation list item rendered in the sidebar without loading
/// full message bodies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationSummary {
    pub id: ConversationId,
    pub title: String,
    pub folder_id: Option<FolderId>,
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<ProviderId>,
    pub provider_kind: ProviderKind,
    pub model_id: String,
    pub params: ModelParams,
}

impl ArenaTarget {
    /// Creates a target routed by [`ProviderKind`] (falling back to the default config for that kind).
    #[must_use]
    pub fn new(
        provider_kind: ProviderKind,
        model_id: impl Into<String>,
        params: ModelParams,
    ) -> Self {
        Self {
            provider_id: None,
            provider_kind,
            model_id: model_id.into(),
            params,
        }
    }

    /// Pins this arena target to a specific [`ProviderId`] instance.
    #[must_use]
    pub const fn with_provider_id(mut self, provider_id: ProviderId) -> Self {
        self.provider_id = Some(provider_id);
        self
    }
}

/// The assistant preset of the window that sends a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePreset {
    /// The window has not received the stored presets, so it cannot tell. The engine then uses
    /// the stored active preset, and offers no MCP tools if it cannot read that.
    Unknown,
    /// No preset is active, so nothing limits the MCP servers.
    None,
    Id(PresetId),
}

impl ActivePreset {
    /// The preset, if the window knows one.
    #[must_use]
    pub const fn id(self) -> Option<PresetId> {
        match self {
            Self::Unknown | Self::None => None,
            Self::Id(id) => Some(id),
        }
    }
}

/// State of opt-in multi-device sync, as shown in Settings. The default is off.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStatus {
    /// Folder the encrypted change log is kept in, or `None` while sync is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_path: Option<String>,
    pub in_progress: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<DateTime<Utc>>,
    /// Other devices with changes that cannot be read until more files arrive.
    /// While this is not zero, this device is not up to date.
    #[serde(default)]
    pub waiting_devices: usize,
    /// Problem found by the most recent run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// A model whose server refused a request because it offered tools.
///
/// Kept apart from [`ModelInfo::supports_tools`], because the model may be in no loaded list.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolRefusal {
    pub provider_id: ProviderId,
    pub provider: ProviderKind,
    pub model_id: String,
}

/// Token facts that the engine works out in the background for the context gauge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TokenMeasurement {
    /// Sizes of attached images. Sent before the event that carries the images.
    Images {
        sizes: Vec<(AttachmentId, ImageSize)>,
    },
    /// Estimated cost of all tool definitions. Sent before [`CoreEvent::McpServersUpdated`].
    ToolSchemas { tokens: usize },
    /// Estimate of a finished request without images next to the input tokens the provider
    /// reported for it.
    Request {
        conversation_id: ConversationId,
        /// The assistant message that the request produced.
        message_id: MessageId,
        provider: ProviderKind,
        model_id: String,
        estimated_tokens: usize,
        reported_input_tokens: u64,
    },
}

/// Arena request that [`CoreEvent::ArenaLeavesDevice`] asks about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArenaRequest {
    /// [`AppCommand::RunArenaFromConversation`] with this prompt.
    Run {
        conversation_id: ConversationId,
        prompt: String,
    },
    /// [`AppCommand::RetryArenaColumn`].
    Retry { session_id: ArenaSessionId },
}

/// Stored data that a window needs before the user can choose a model or send anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredData {
    Providers,
    Presets,
    Preferences,
}

impl StoredData {
    /// The name in messages for the user, as in "Shale could not read your providers".
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Providers => "providers",
            Self::Presets => "presets",
            Self::Preferences => "settings",
        }
    }
}

/// Snapshot of local SQLite database compaction and maintenance state shown in Settings → Data.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DatabaseMaintenanceStatus {
    /// Logical database size (`page_count * page_size`) in bytes.
    pub database_bytes: u64,
    /// Reclaimable freelist bytes currently in the database.
    pub free_bytes: u64,
    /// `true` when the database still uses legacy non-incremental `auto_vacuum`
    /// and needs a one-time full `VACUUM`.
    pub legacy_compaction_needed: bool,
    /// `true` when `legacy_compaction_needed` and the database exceeds the 256 MiB
    /// automatic background compaction cap, so explicit manual compaction is required.
    pub exceeds_auto_compaction_limit: bool,
    /// Estimated free bytes required on the database volume for a full `VACUUM`.
    pub required_db_volume_bytes: u64,
    /// Estimated free bytes required in SQLite's temp directory for a full `VACUUM`.
    pub required_temp_volume_bytes: u64,
    /// `true` while an explicit manual compaction is currently running.
    pub compaction_in_progress: bool,
    /// `true` while a non-destructive attachment-blob audit/GC pass is currently running.
    pub attachment_gc_in_progress: bool,
}

/// Outcome of an explicit manual database compaction requested from Settings → Data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DatabaseCompactionResult {
    Completed {
        bytes_before: u64,
        bytes_after: u64,
        wal_truncated: bool,
    },
    NotNeeded {
        released_pages: i64,
        bytes_before: u64,
        bytes_after: u64,
    },
    InsufficientSpace {
        required_bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        available_bytes: Option<u64>,
    },
    Cancelled,
    Failed {
        reason: String,
    },
}

/// Outcome of a non-destructive attachment-blob audit, link repair, and orphan GC pass.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AttachmentBlobMaintenanceSummary {
    pub total_blobs: u64,
    pub total_blob_bytes: u64,
    pub dangling_blob_refs: u64,
    pub messages_with_dangling_refs: u64,
    pub unreadable_messages: u64,
    pub links_rebuilt: u64,
    pub stale_links_removed: u64,
    pub orphaned_blobs_deleted: u64,
    pub reclaimed_bytes: u64,
}
