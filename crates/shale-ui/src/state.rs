//! Reactive UI state model, `CoreEvent` reducer, showcase fixture, and 10k-message dataset.
//!
//! `shale-ui` never performs disk or network I/O; all state mutations either stay
//! strictly local to the view or emit [`shale_core::AppCommand`] via [`CommandCallback`].

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::activity::{ActivityEvent, ActivitySource, ActivityTracker};
use crate::fallback::{StandIn, is_missing_key_error};
use crate::selection::{AnswerSource, ChatSelection};
use crate::status::{AnnouncedAction, AnnouncementQueue, NotificationLogEntry};
use chrono::{
    DateTime, Datelike as _, Duration, FixedOffset, Local, NaiveDate, NaiveTime, Offset as _,
    TimeZone, Utc,
};
use serde_json::json;
use shale_core::late_keychain_note;
use shale_core::local_runtime::{ModelHost, OllamaSettings, ServedContext};
use shale_core::mcp::parse_scoped_tool_key;
use shale_core::shortcut::{GlobalShortcut, Platform, parse_shortcut};
use shale_core::usage_by_day::{UsageByDay, UsageChart, UsageTotals};
use shale_core::vision::{ModelVisionSupport, vision_support_by_name};
use shale_core::{
    ActivePreset, AppCommand, AppPreferences, ArenaColumn, ArenaRequest, ArenaSession,
    ArenaSessionId, ArenaSessionSummary, ArenaTarget, ArtifactHistory, ArtifactRevision,
    AssistantPreset, Attachment, AttachmentId, AttachmentKind, AttachmentRefusal, AudioCapability,
    AutoTitleMode, BranchMapRow, BudgetStatus, ContextWindowBudget, Conversation, ConversationId,
    ConversationSummary, ConversationTree, CoreEvent, CostPeriod, CostSummary,
    DEFAULT_DIFF_CONTEXT_LINES, DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT, DEFAULT_MODEL_ID,
    DEFAULT_OPENAI_MODEL_ID, DEFAULT_SYSTEM_DARK_THEME, DEFAULT_SYSTEM_LIGHT_THEME,
    DictationStatus, DiscoveredRuntimeSummary, EndpointClass, ExportFormat, Folder, FolderId,
    GlobalHotkeyState, GlobalHotkeyStatus, HtmlExportOptions, HtmlExportReport, ImageSize,
    ImageTokenRule, ImageUsage, ImportSummary, IndexedFileEntry, InstalledLocalModel,
    KnowledgeFileStatus, KnowledgeIndexReport, KnowledgeIndexState, KnowledgePreviewHit,
    MAX_ARENA_COLUMNS, McpCatalog, McpPromptSpec, McpRequestId, McpResourceSpec,
    McpResourceTemplateSpec, McpServerAuth, McpServerConfig, McpServerStatus, McpToolAnnotations,
    McpToolHint, McpToolSpec, McpTransport, MentionCategory, MentionTrigger, Message, MessageId,
    MessageStatus, ModelCostBreakdown, ModelInfo, ModelParams, ModelRatings, Notice, NoticeScope,
    NotificationDuration, NotificationLevel, PresetId, PresetInstance, PromptLibrary, PromptSource,
    PromptTemplate, ProviderChoiceError, ProviderConfig, ProviderId, ProviderKind, ProviderPrice,
    RatedReply, ReadAloudStatus, ReasoningEffort, ReplyPricing, ReplyRating, RequestLimits,
    ResponseLatency, Role, SearchHit, SearchIndexStatus, ShaleThemeTokens, SpendGuardrail,
    SpendScope, SpendStatus, StoredData, SyncStatus, Thumb, TokenEstimator, TokenMeasurement,
    TokenUsage, ToolApprovalState, ToolCallId, ToolCallRecord, ToolRefusal, UiLocale, UnsentDraft,
    UpdateCheckStatus, VoiceConfig, VoiceSessionId, WindowId, builtin_model_catalog,
    builtin_presets, estimate_cost_for_model, estimate_message_tokens,
    estimate_message_tokens_without_images, estimate_tokens, estimate_tool_schema_tokens,
    estimate_turn_cost_usd, extract_tree_artifacts, fold_for_match, inline_image_data,
    is_builtin_theme_name, is_image_generation_model, move_text_to_reasoning, next_image_price_usd,
    normalize_lowercase_char, request_limits, reserved_output_tokens, server_address,
};

use crate::actions::global_shortcut_rules;
use crate::context_gauge::{ContextGauge, NextRequest, NextTurnEstimate};
use crate::distinct_names::distinct_names;
use crate::folder_setup::FolderUiState;
use crate::local_models::LocalModelsPanel;
use crate::model_picker::ModelPickerCache;

pub use shale_core::SendMode;

use shale_core::PreferenceChange;

use crate::plain_text::strip_markdown_plain;
use crate::theme::{format_bytes, format_number};

/// Item that a [`PendingDelete`] removes once the user confirms it.
#[derive(Debug, Clone, PartialEq)]
pub enum DeleteTarget {
    Conversation {
        conversation_id: ConversationId,
        message_count: usize,
        /// `None` until the engine has counted the branches of a thread that is not open.
        branch_count: Option<usize>,
    },
    ApiKey {
        provider_id: ProviderId,
        provider: ProviderKind,
        account: String,
    },
    WebSearchKey {
        backend: shale_core::WebSearchBackend,
    },
    ProviderConfig {
        provider_id: ProviderId,
    },
    Preset {
        preset_id: PresetId,
    },
    PromptTemplate {
        template_id: String,
        command: String,
    },
    KnowledgeFolder {
        folder_id: String,
        /// From [`KnowledgeFolder::remove_question`].
        question: String,
    },
    McpServer {
        server_id: String,
    },
    LocalModel {
        provider_id: ProviderId,
        /// Server that the dialog names. The model is deleted there or not at all.
        base_url: String,
        /// Replaced when the server lists the model again while the dialog is open.
        model: InstalledLocalModel,
    },
}

/// Delete request awaiting confirmation. Nothing is removed and no command is emitted until then.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingDelete {
    pub target: DeleteTarget,
    /// User-visible name of the item, shown in the dialog.
    pub name: String,
}

/// Number of past Arena runs requested per history page.
pub const ARENA_HISTORY_PAGE_SIZE: usize = 100;

/// Provider, model and parameters that a window starts new chats with.
#[derive(Debug, Clone, PartialEq)]
struct ChatSettings {
    provider_id: Option<ProviderId>,
    provider_id_is_exact: bool,
    model_was_picked: bool,
    scanned_url: Option<String>,
    provider: ProviderKind,
    model_id: String,
    is_stand_in: bool,
    params: ModelParams,
}

impl ChatSettings {
    fn stored(preferences: &AppPreferences) -> Self {
        Self {
            provider_id: preferences.active_provider_id,
            provider_id_is_exact: preferences.active_provider_id_is_exact,
            model_was_picked: preferences.active_model_was_picked,
            scanned_url: preferences.active_scanned_url.clone(),
            provider: preferences.active_provider,
            model_id: preferences.active_model_id.clone(),
            is_stand_in: preferences.active_model_is_stand_in,
            params: preferences.model_params.clone(),
        }
    }
}

/// Arena history list shown in place of the comparison columns while open.
#[derive(Debug, Clone, Default)]
pub struct ArenaHistoryState {
    pub open: bool,
    /// Past runs, newest first. `None` until the engine has answered the first request.
    pub sessions: Option<Vec<ArenaSessionSummary>>,
    /// Whether the latest request failed, so that the list stops waiting for an answer.
    pub load_failed: bool,
    /// Whether the store holds runs older than the ones in `sessions`.
    pub has_more: bool,
    /// Number of runs requested so far; grows by [`ARENA_HISTORY_PAGE_SIZE`].
    pub limit: usize,
    /// Row waiting for the user to confirm a permanent delete.
    pub confirm_delete: Option<ArenaSessionId>,
    /// Run this window asked to reopen. A reply to an older request is ignored.
    pub pending_reopen: Option<ArenaSessionId>,
}

/// Callback invoked by the UI whenever user interaction emits a [`shale_core::AppCommand`].
pub type CommandCallback = Arc<dyn Fn(AppCommand) + Send + Sync>;

/// Viewport width breakpoint below which the right Inspector auto-collapses unless pinned open.
pub const INSPECTOR_AUTO_COLLAPSE_WIDTH: f32 = 1180.0;

/// Viewport width breakpoint below which opening the Artifact Pane auto-collapses the Inspector.
pub const ARTIFACT_PANE_AUTO_COLLAPSE_WIDTH: f32 = 1280.0;

pub use shale_core::artifact::{
    ARTIFACT_PANE_DEFAULT_WIDTH, ARTIFACT_PANE_MAX_WIDTH, ARTIFACT_PANE_MIN_WIDTH,
};

/// Maximum number of message citation entries retained in memory across conversations.
///
/// Eviction prioritizes inactive conversations in least-recently-used order so citations
/// belonging to the active conversation stay intact unless the active conversation alone
/// exceeds this cap.
pub const MAX_CACHED_MESSAGE_CITATIONS: usize = 256;

/// Stage of the dictation this window started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictationPhase {
    /// Requested, but the microphone is not open yet.
    Starting,
    /// The microphone is on.
    Recording,
    /// The microphone went away, the limit was reached, or the recording could not
    /// be sent. The audio waits for the user to transcribe or discard it.
    Interrupted,
    /// Recording ended and a transcript is on its way.
    Transcribing,
}

/// Dictation started from this window. Sessions of other windows are not tracked,
/// so their transcripts never land in this window's draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictationSession {
    pub session_id: VoiceSessionId,
    pub phase: DictationPhase,
    /// The recording was thrown away and only waits for the engine to confirm
    /// that the microphone is closed. A transcript that was already on its way
    /// is dropped.
    pub discarded: bool,
}

/// Message being read aloud. Playback is shared by all windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadAloudSession {
    pub session_id: VoiceSessionId,
    pub message_id: MessageId,
}

/// Built-in inline slash command surfaced in the Composer `/` menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: &'static str,
    pub description: &'static str,
    pub category: &'static str,
    pub is_action: bool,
    pub template: &'static str,
}

/// Actionable item shown in the Composer inline `@` context mention popover.
#[derive(Debug, Clone, PartialEq)]
pub enum MentionEntry {
    /// Expands the mention query into a category (`@file `, `@folder `, `@knowledge `, `@url `, `@mcp `).
    SelectCategory(MentionCategory),
    /// Attaches an indexed local file via [`AppCommand::AttachFiles`].
    AttachIndexedFile(IndexedFileEntry),
    /// Opens the native OS file picker to attach local files.
    BrowseFile,
    /// Enables a local [`KnowledgeFolder`] to ground this turn with cited RAG passages.
    AttachKnowledgeFolder {
        folder_id: String,
        name: String,
        indexed_files: usize,
        enabled: bool,
    },
    /// Opens Settings / folder picker to register and index a new local folder.
    AddLocalFolder,
    /// Attaches a specific retrieved passage (`path:start-end`) as a `TextSnippet` chip.
    AttachKnowledgePassage(KnowledgePreviewHit),
    /// Fetches and attaches a public `https://` URL off-thread.
    FetchUrl(String),
    /// Reads and attaches a resource listed by a connected MCP server.
    AttachMcpResource(McpResourceSpec),
    /// Opens the URI variable form of an MCP resource template.
    FillMcpResourceTemplate(McpResourceTemplateSpec),
}

/// MCP prompt or resource request whose reply has not arrived yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMcpRequest {
    pub id: McpRequestId,
    /// `"{server}: {prompt or URI}"`, shown while loading and on failure.
    pub label: String,
}

/// What to add at the end of `draft` so that `text` follows as its own paragraph.
pub(crate) fn text_below_draft(draft: &str, text: &str) -> String {
    let separator = if draft.is_empty() || draft.ends_with("\n\n") {
        ""
    } else if draft.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    format!("{separator}{text}")
}

/// Maximum MCP prompts listed in the `/` menu at once; typing narrows the list.
const MAX_MCP_PROMPT_MENU_ITEMS: usize = 50;

/// Ordered catalog of built-in Composer `/` slash commands.
pub const BUILTIN_SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "/summarize",
        description: "Summarize the conversation or pasted content concisely",
        category: "PROMPT",
        is_action: false,
        template: "Summarize the key points, decisions, and next steps concisely:\n\n",
    },
    SlashCommand {
        name: "/explain",
        description: "Explain code, systems, or trade-offs step by step",
        category: "PROMPT",
        is_action: false,
        template: "Explain how this works step by step, including edge cases:\n\n",
    },
    SlashCommand {
        name: "/review",
        description: "Review code for correctness, security, and performance",
        category: "PROMPT",
        is_action: false,
        template: "Review this code for bugs, security risks, and performance issues:\n\n",
    },
    SlashCommand {
        name: "/fix",
        description: "Diagnose root cause and propose a clean fix",
        category: "PROMPT",
        is_action: false,
        template: "Diagnose the root cause and fix the following issue:\n\n",
    },
    SlashCommand {
        name: "/refactor",
        description: "Simplify structure without changing external behavior",
        category: "PROMPT",
        is_action: false,
        template: "Refactor this code for clarity, maintainability, and zero regressions:\n\n",
    },
    SlashCommand {
        name: "/tests",
        description: "Write thorough unit and edge-case tests",
        category: "PROMPT",
        is_action: false,
        template: "Write comprehensive unit and edge-case tests for:\n\n",
    },
    SlashCommand {
        name: "/arena",
        description: "Open 4-model side-by-side Arena comparison",
        category: "ACTION",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/theme",
        description: "Cycle to the next built-in color theme",
        category: "ACTION",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/clear",
        description: "Start a fresh empty conversation",
        category: "ACTION",
        is_action: true,
        template: "",
    },
];

/// Built-in slash action commands shown in the **COMMANDS** group of the Composer `/` menu.
pub const BUILTIN_SLASH_ACTIONS: &[SlashCommand] = &[
    SlashCommand {
        name: "/fork",
        description: "Fork the active conversation from the current branch",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/arena",
        description: "Open 4-model side-by-side Arena comparison",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/image",
        description: "Generate an image from a text description",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/system",
        description: "Edit this chat's system prompt (or the default for new chats when none is open)",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/export",
        description: "Open conversation export in Settings → Data",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/theme",
        description: "Cycle to the next built-in color theme",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/clear",
        description: "Start a fresh empty conversation",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
];

/// Unified entry in the Composer `/` slash-command popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashMenuItem {
    /// Reusable prompt template from [`PromptLibrary`].
    Prompt(PromptTemplate),
    /// Prompt offered by a connected MCP server.
    McpPrompt(McpPromptMenuItem),
    /// Built-in workspace command (`/fork`, `/arena`, `/image`, `/system`, `/export`, `/theme`, `/clear`).
    Action(SlashCommand),
}

/// MCP server prompt as listed in the Composer `/` menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpPromptMenuItem {
    /// `/server:prompt`, without whitespace so that it can be typed in full.
    pub command: String,
    pub server_name: String,
    pub prompt: McpPromptSpec,
}

impl SlashMenuItem {
    /// Display command name (including leading `/`).
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Prompt(tpl) => &tpl.command,
            Self::McpPrompt(item) => &item.command,
            Self::Action(cmd) => cmd.name,
        }
    }
}

/// Quick-add OpenAI-compatible provider preset shown in Settings -> Providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub base_url: &'static str,
    pub default_model: &'static str,
    pub tagline: &'static str,
}

/// Curated OpenAI-compatible provider presets matching `shale-providers::presets`.
pub const BUILTIN_PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "groq",
        name: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        default_model: "openai/gpt-oss-120b",
        tagline: "Ultra-low latency LPU inference",
    },
    ProviderPreset {
        id: "deepseek",
        name: "DeepSeek",
        base_url: "https://api.deepseek.com/v1",
        default_model: "deepseek-flash",
        tagline: "Reasoning & code generation",
    },
    ProviderPreset {
        id: "together",
        name: "Together AI",
        base_url: "https://api.together.xyz/v1",
        default_model: "moonshotai/Kimi-K3.1-Pro",
        tagline: "Open-weights serverless endpoints",
    },
    ProviderPreset {
        id: "mistral",
        name: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        default_model: "mistral-large-latest",
        tagline: "European frontier models",
    },
    ProviderPreset {
        id: "perplexity",
        name: "Perplexity",
        base_url: "https://api.perplexity.ai",
        default_model: "sonar-pro",
        tagline: "Live search-grounded Sonar models",
    },
    ProviderPreset {
        id: "xai",
        name: "xAI Grok",
        base_url: "https://api.x.ai/v1",
        default_model: "grok-3",
        tagline: "Grok reasoning & real-time context",
    },
    ProviderPreset {
        id: "cerebras",
        name: "Cerebras",
        base_url: "https://api.cerebras.ai/v1",
        default_model: "gpt-oss-120b",
        tagline: "Wafer-scale high-tok/s inference",
    },
    ProviderPreset {
        id: "fireworks",
        name: "Fireworks AI",
        base_url: "https://api.fireworks.ai/inference/v1",
        default_model: "accounts/fireworks/models/deepseek-r1",
        tagline: "Fast open-weights & function calling",
    },
];

/// Local knowledge folder attached to the workspace for citation-backed answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeFolder {
    pub id: String,
    pub name: String,
    pub path: String,
    pub indexed_files: usize,
    pub chunk_count: usize,
    /// Chunks with a semantic vector for the configured embedding model, or
    /// `None` when semantic embeddings are not configured.
    pub semantic_chunk_count: Option<usize>,
    /// Default for conversations without their own override. Use
    /// [`ShaleUiState::is_knowledge_folder_active`] for the open conversation.
    pub enabled: bool,
    /// What the last index run left out, if the folder has been indexed.
    pub index_report: Option<KnowledgeIndexReport>,
    pub index_state: KnowledgeIndexState,
    pub last_indexed_at: Option<DateTime<Utc>>,
    /// Approximate database space used by the index, if it was measured.
    pub storage_bytes: Option<u64>,
}

impl KnowledgeFolder {
    /// Short label for an index that is not simply ready to use.
    #[must_use]
    pub fn index_badge(&self) -> Option<&'static str> {
        match self.index_state {
            KnowledgeIndexState::Never => Some("Needs indexing"),
            KnowledgeIndexState::Stopped => Some("Indexing stopped"),
            KnowledgeIndexState::Queued => Some("Waiting to index…"),
            KnowledgeIndexState::Indexing => Some("Indexing…"),
            KnowledgeIndexState::Unreachable => Some("Not reachable"),
            KnowledgeIndexState::Failed(_) => Some("Indexing failed"),
            KnowledgeIndexState::Ready => None,
        }
    }

    /// Age and size of the stored index, as in `Indexed 3h ago · 41.0 MB`.
    #[must_use]
    pub fn index_summary(&self) -> Option<String> {
        let mut summary = match relative_time_short(self.last_indexed_at?).as_str() {
            "now" => "Indexed just now".to_owned(),
            age => format!("Indexed {age} ago"),
        };
        if let Some(bytes) = self.storage_bytes {
            summary.push_str(&format!(" · {}", format_bytes(bytes)));
        }
        Some(summary)
    }

    /// Whether an index run of this folder waits or is in progress.
    #[must_use]
    pub fn is_being_indexed(&self) -> bool {
        matches!(
            self.index_state,
            KnowledgeIndexState::Queued | KnowledgeIndexState::Indexing
        )
    }

    /// Label of the button that starts an index run.
    #[must_use]
    pub fn index_action(&self) -> &'static str {
        match self.index_state {
            KnowledgeIndexState::Never => "Resume indexing",
            KnowledgeIndexState::Stopped => "Try again",
            _ => "Reindex",
        }
    }

    /// Whether the user can confirm that the files of an unreachable folder are gone.
    #[must_use]
    pub fn can_index_as_is(&self) -> bool {
        self.index_state == KnowledgeIndexState::Unreachable && self.indexed_files > 0
    }

    /// What went wrong in the last index run, and what the user can do about it.
    #[must_use]
    pub fn index_problem(&self) -> Option<String> {
        match &self.index_state {
            KnowledgeIndexState::Unreachable if self.can_index_as_is() => Some(
                "The folder is missing, empty or holds other files, so its earlier index was kept and chats can still quote it. If its drive or share is away, reconnect it and reindex. If you emptied the folder yourself, choose “Index as it is now” or remove it."
                    .into(),
            ),
            KnowledgeIndexState::Unreachable => Some(
                "The folder is missing. Reconnect its drive or share and reindex, or remove the folder."
                    .into(),
            ),
            KnowledgeIndexState::Stopped => Some(
                "The first index of this folder was stopped before it was complete, and does not start by itself again. Try again, or remove the folder."
                    .into(),
            ),
            KnowledgeIndexState::Failed(reason) => Some(reason.clone()),
            _ => None,
        }
    }

    /// Question asked before the folder is removed.
    #[must_use]
    pub fn remove_question(&self) -> String {
        let index = match self.indexed_files {
            0 => "index".to_owned(),
            files => format!("{}-file index", format_number(files as u64)),
        };
        let alternative = if self.enabled {
            "To keep the index, turn the folder off instead."
        } else {
            "The folder is already turned off, so chats do not use it."
        };
        format!(
            "Remove “{}” and delete its {index}? Your own files stay where they are. {alternative}",
            self.name
        )
    }

    /// One line counting the files the last index run could not use, or `None`
    /// when there were none.
    #[must_use]
    pub fn skipped_files_summary(&self) -> Option<String> {
        let report = self.index_report.as_ref()?;
        let files = |count: usize| {
            let noun = if count == 1 { "file" } else { "files" };
            (format_number(count as u64), noun)
        };
        let mut parts = Vec::new();
        if report.failed_count > 0 {
            let (count, noun) = files(report.failed_count);
            parts.push(format!("{count} {noun} could not be indexed"));
        }
        if report.online_only_count > 0 {
            let (count, noun) = files(report.online_only_count);
            parts.push(format!("{count} online-only {noun} skipped"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// Warning for a folder over the index size limit, or `None` when the whole
    /// folder was covered.
    #[must_use]
    pub fn index_limit_notice(&self) -> Option<String> {
        let report = self.index_report.as_ref().filter(|r| r.truncated)?;
        let at_least = if report.scan_incomplete {
            "at least "
        } else {
            ""
        };
        Some(format!(
            "Indexed {} of {at_least}{} files (limit reached). To index the rest, exclude files with a .shaleignore file or add smaller subfolders instead.",
            format_number(self.indexed_files as u64),
            format_number(report.eligible_files as u64),
        ))
    }
}

/// Files processed so far by a folder index. `total` is `0` while the index is
/// queued or still scanning the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnowledgeIndexProgress {
    pub done: usize,
    pub total: usize,
}

impl KnowledgeIndexProgress {
    /// Short status shown in place of the folder's file count.
    #[must_use]
    pub fn label(self) -> String {
        if self.total == 0 {
            "Preparing index".to_owned()
        } else {
            format!("Indexing {}/{}", self.done, self.total)
        }
    }
}

impl KnowledgeFolder {
    /// Index size shown on the folder card, with semantic coverage when semantic
    /// embeddings are configured.
    #[must_use]
    pub fn stats_label(&self) -> String {
        let mut label = format!("{} files", self.indexed_files);
        if self.chunk_count > 0 {
            label.push_str(&format!(" · {} chunks", self.chunk_count));
            if let Some(semantic) = self.semantic_chunk_count {
                label.push_str(&format!(" · {semantic}/{} semantic", self.chunk_count));
            }
        }
        label
    }
}

/// Citation reference displayed as `[1]` pills and in the collapsible `Sources (N)` drawer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeCitation {
    pub index: usize,
    /// Display name of the knowledge folder that `path` is relative to, or
    /// `Web` for web citations.
    pub folder_name: String,
    pub path: String,
    /// 1-indexed inclusive line range covered by `excerpt`.
    pub start_line: usize,
    pub end_line: usize,
    pub excerpt: String,
    /// Source page for web citations; `None` for local knowledge passages.
    pub url: Option<String>,
    pub file_status: KnowledgeFileStatus,
}

impl From<shale_core::KnowledgeCitation> for KnowledgeCitation {
    fn from(citation: shale_core::KnowledgeCitation) -> Self {
        Self {
            index: citation.citation_index,
            folder_name: citation.folder_name,
            path: citation.relative_path,
            start_line: citation.start_line,
            end_line: citation.end_line,
            excerpt: citation.excerpt,
            url: citation.url,
            file_status: citation.file_status,
        }
    }
}

impl KnowledgeCitation {
    /// Notice for a file that is no longer the one the reply was based on.
    #[must_use]
    pub fn status_notice(&self) -> Option<&'static str> {
        match self.file_status {
            KnowledgeFileStatus::Unknown | KnowledgeFileStatus::Unchanged => None,
            KnowledgeFileStatus::Changed => {
                Some("File differs from the version used for this reply")
            }
            KnowledgeFileStatus::Missing => Some("File not found"),
            KnowledgeFileStatus::FolderRemoved => Some("Folder is not in Local Knowledge"),
        }
    }

    /// Formats the path and line range as `path:12` or `path:12-48`. A web
    /// citation is just its page title.
    #[must_use]
    pub fn location(&self) -> String {
        format!("{}{}", self.path, self.line_suffix())
    }

    /// Formats only the line range, as `:12` or `:12-48`. Empty for web pages.
    #[must_use]
    pub fn line_suffix(&self) -> String {
        if self.url.is_some() {
            String::new()
        } else if self.start_line == self.end_line {
            format!(":{}", self.start_line)
        } else {
            format!(":{}-{}", self.start_line, self.end_line)
        }
    }
}

/// Auto-computed semantic winner badges for a single Arena comparison column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArenaColumnBadges {
    pub fastest_ttft: bool,
    pub lowest_cost: bool,
    pub highest_tps: bool,
}

/// A [`PreferenceChange`] made in this window that no `PreferencesLoaded` has confirmed yet.
#[derive(Debug, Clone)]
pub struct UnconfirmedPreference {
    pub change: PreferenceChange,
    pub progress: PreferenceSaveProgress,
    /// When the user made the change, to order the changes of several windows.
    pub changed_at: std::time::Instant,
}

/// How far an [`UnconfirmedPreference`] got on its way to the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceSaveProgress {
    /// Waits for a pause in typing.
    Waiting,
    /// Sent to the engine, which has not answered yet.
    Sent,
    /// The engine could not save it. The window keeps showing it and sends it again with the
    /// next change, but a value stored later by another window is newer and replaces it.
    Failed,
}

static NEXT_CREATE_CONVERSATION_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// Allocates a process-wide unique request ID for [`AppCommand::CreateConversation`] so
/// concurrent creates across multiple windows never collide.
#[must_use]
pub fn next_create_conversation_request_id() -> u64 {
    NEXT_CREATE_CONVERSATION_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

/// A model together with the provider instance that serves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelSelection {
    pub(crate) provider_id: Option<ProviderId>,
    pub(crate) provider: ProviderKind,
    pub(crate) model_id: String,
}

/// First message of a new chat. The engine has it already; this copy gives the text back when
/// the chat could not be created, and is dropped at the matching [`CoreEvent::ConversationCreated`].
#[derive(Debug, Clone)]
pub struct PendingSend {
    pub request_id: u64,
    pub content: String,
    pub attachments: Vec<Attachment>,
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub model_id: String,
    pub params: ModelParams,
    pub use_knowledge: bool,
    /// Knowledge folder choices of the blank chat the message was sent from.
    pub knowledge_overrides: HashMap<String, bool>,
}

/// Conversation action that calls the active model outside the composer's own send path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaidAction {
    Regenerate,
    Continue,
    CompactBranch,
    RegenerateTitle,
}

impl PaidAction {
    /// Button label that confirms the action from the over-budget banner.
    #[must_use]
    pub const fn confirm_label(self) -> &'static str {
        match self {
            Self::Regenerate => "Regenerate anyway",
            Self::Continue => "Continue anyway",
            Self::CompactBranch => "Compact anyway",
            Self::RegenerateTitle => "Retitle anyway",
        }
    }

    /// Notice title shown when the held action is dropped before the user confirms it.
    #[must_use]
    pub const fn dropped_title(self) -> &'static str {
        match self {
            Self::Regenerate => "Regenerate Cancelled",
            Self::Continue => "Continue Cancelled",
            Self::CompactBranch => "Compact Cancelled",
            Self::RegenerateTitle => "Retitle Cancelled",
        }
    }
}

/// Command held back by the over-budget confirmation, replayed unchanged once confirmed.
///
/// The other fields record what the command was built from. It is only valid while they still
/// match the UI state, so a confirmation never bills a model or branch the user has left.
#[derive(Debug, Clone)]
pub struct PendingPaidCommand {
    pub action: PaidAction,
    pub conversation_id: ConversationId,
    pub active_leaf: Option<MessageId>,
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub model_id: String,
    pub params: ModelParams,
    pub use_knowledge: bool,
    /// Model that `command` will be billed for, as named in the question. It can differ from
    /// `model_id`, see [`AutoTitleMode::title_model_id`].
    pub billed_model_id: Option<String>,
    pub command: AppCommand,
}

/// Quick Ask request waiting for the over-budget confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickAskPaidAction {
    /// Stream the answer in place inside the Quick Ask card.
    Ask,
    /// Open a full chat that streams a fresh answer.
    OpenInChat,
}

/// Conversation branch that the next Arena runs continue, chosen with "Arena from here".
#[derive(Debug, Clone, PartialEq)]
pub struct ArenaBranchPoint {
    pub conversation_id: ConversationId,
    /// Last message sent to the models before the Arena prompt.
    pub leaf_id: MessageId,
    pub title: String,
    pub message_count: usize,
    /// Parameters of this conversation, for columns without their own. The user can open another
    /// conversation before the run.
    pub params: ModelParams,
}

/// Arena request that waits for the user, because its chat ran locally and `columns` are hosted.
///
/// "Send anyway" sends `command` as it was, so the answer covers exactly what was asked.
#[derive(Debug, Clone)]
pub struct PendingArenaLeave {
    pub(crate) command: AppCommand,
    pub(crate) columns: Vec<usize>,
    /// The columns on screen when the question came. Another set needs a new question.
    slots: Vec<ArenaTarget>,
}

/// Top-level workspace mode shown in the title bar segmented switcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppMode {
    Chat,
    Arena,
    Settings,
}

impl AppMode {
    /// Human-readable segment label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Chat => "Chat",
            Self::Arena => "Arena",
            Self::Settings => "Settings",
        }
    }

    /// Key of the translated label in the message catalogs.
    #[must_use]
    pub const fn message_key(self) -> &'static str {
        match self {
            Self::Chat => "mode-chat",
            Self::Arena => "mode-arena",
            Self::Settings => "mode-settings",
        }
    }
}

/// What the MCP button in the composer shows and does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerMcpStatus {
    /// At least one server is enabled. The button pauses all enabled servers.
    On { servers: usize },
    /// Every server is off and the button brings back the ones that it paused.
    Paused { servers: usize },
    /// Every server is off and the button has none to bring back, so it opens the list.
    NoneEnabled,
}

impl ComposerMcpStatus {
    /// Tooltip and screen reader name: the state, then what pressing the button does.
    #[must_use]
    pub fn label(self, tool_count: usize) -> String {
        let count = |n: usize, noun: &str| format!("{n} {noun}{}", if n == 1 { "" } else { "s" });
        match self {
            Self::On { servers } => format!(
                "MCP is on: {} from {}. Press to turn off.",
                count(tool_count, "tool"),
                count(servers, "server")
            ),
            Self::Paused { servers } => format!(
                "MCP is off. Press to turn on {} that this button turned off.",
                count(servers, "server")
            ),
            Self::NoneEnabled => {
                "MCP is off: no server is enabled. Press to open the list of servers.".into()
            }
        }
    }
}

/// Sub-navigation pages inside the Settings workspace mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsTab {
    General,
    Providers,
    Mcp,
    Appearance,
    Presets,
    Prompts,
    Keybindings,
    UsageCost,
    Data,
}

impl SettingsTab {
    /// Ordered list of all settings sections.
    pub const ALL: &'static [Self] = &[
        Self::General,
        Self::Providers,
        Self::Mcp,
        Self::Appearance,
        Self::Presets,
        Self::Prompts,
        Self::Keybindings,
        Self::UsageCost,
        Self::Data,
    ];

    /// Human-readable navigation label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Providers => "Providers",
            Self::Mcp => "MCP Servers",
            Self::Appearance => "Appearance",
            Self::Presets => "Presets",
            Self::Prompts => "Prompts",
            Self::Keybindings => "Keybindings",
            Self::UsageCost => "Usage & Cost",
            Self::Data => "Data",
        }
    }

    /// Key of the translated navigation label in the message catalogs.
    #[must_use]
    pub const fn message_key(self) -> &'static str {
        match self {
            Self::General => "settings-tab-general",
            Self::Providers => "settings-tab-providers",
            Self::Mcp => "settings-tab-mcp",
            Self::Appearance => "settings-tab-appearance",
            Self::Presets => "settings-tab-presets",
            Self::Prompts => "settings-tab-prompts",
            Self::Keybindings => "settings-tab-keybindings",
            Self::UsageCost => "settings-tab-usage",
            Self::Data => "settings-tab-data",
        }
    }
}

/// Rolling window size for frame-interval averaging and p95 calculation.
const FRAME_TIMING_WINDOW: usize = 60;
/// Ignore inter-frame gaps longer than 2 seconds (e.g. window suspended,
/// minimized, or idle before sampling resumed) so stale pauses do not skew
/// the rolling FPS readout.
const MAX_FRAME_INTERVAL_MS: f32 = 2_000.0;
/// Minimum positive frame interval (0.1 ms = 10,000 fps) to guard against
/// zero-duration clock ticks on coarse timers.
const MIN_FRAME_INTERVAL_MS: f32 = 0.1;

/// Live client telemetry displayed in the title bar performance chip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PerfMetrics {
    /// Resident process memory in MiB (`0.0` before the first RSS sample).
    pub rss_mb: f32,
    /// Measured frames per second from the rolling frame-interval window, or
    /// `None` before any frame intervals have been measured.
    pub fps: Option<f32>,
    /// Rolling average frame interval in milliseconds, or `None` before samples exist.
    pub frame_time_ms: Option<f32>,
    /// Rolling 95th-percentile frame interval in milliseconds, or `None` before samples exist.
    pub p95_frame_ms: Option<f32>,
}

impl Default for PerfMetrics {
    fn default() -> Self {
        Self {
            rss_mb: 0.0,
            fps: None,
            frame_time_ms: None,
            p95_frame_ms: None,
        }
    }
}

impl PerfMetrics {
    /// Formats the resident memory readout, or `"-- MB"` when no positive sample exists.
    #[must_use]
    pub fn rss_label(&self) -> String {
        if self.rss_mb.is_finite() && self.rss_mb > 0.0 {
            format!("{:.0} MB", self.rss_mb)
        } else {
            "-- MB".to_owned()
        }
    }

    /// Formats the measured FPS readout, or `"--"` before frame samples exist.
    #[must_use]
    pub fn fps_label(&self) -> String {
        match self.fps {
            Some(fps) if fps.is_finite() && fps > 0.0 => format!("{fps:.0} fps"),
            _ => "--".to_owned(),
        }
    }

    /// Formats a descriptive accessibility summary including avg/p95 frame time when measured.
    #[must_use]
    pub fn summary_label(&self) -> String {
        let rss = self.rss_label();
        let fps = self.fps_label();
        match (self.frame_time_ms, self.p95_frame_ms) {
            (Some(avg), Some(p95)) if avg.is_finite() && p95.is_finite() => {
                format!("Performance: {rss} · {fps} (avg {avg:.1} ms, p95 {p95:.1} ms)")
            }
            _ => format!("Performance: {rss} · {fps}"),
        }
    }
}

/// Fixed-capacity rolling frame-interval sampler that computes average FPS,
/// mean frame time, and p95 frame time without per-frame heap allocations.
#[derive(Debug, Clone)]
pub struct FrameTimingTracker {
    samples_ms: [f32; FRAME_TIMING_WINDOW],
    len: usize,
    cursor: usize,
    last_frame_at: Option<std::time::Instant>,
    last_published_at: Option<std::time::Instant>,
}

impl Default for FrameTimingTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameTimingTracker {
    /// Creates an empty tracker with no frame samples.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            samples_ms: [0.0; FRAME_TIMING_WINDOW],
            len: 0,
            cursor: 0,
            last_frame_at: None,
            last_published_at: None,
        }
    }

    /// Forgets the previous frame but keeps the samples, so that the time without frames
    /// that follows is not measured as one slow frame.
    pub fn pause(&mut self) {
        self.last_frame_at = None;
    }

    /// Clears all buffered frame samples and resets timing state.
    pub fn reset(&mut self) {
        self.len = 0;
        self.cursor = 0;
        self.last_frame_at = None;
        self.last_published_at = None;
    }

    /// Number of valid frame-interval samples currently in the rolling window.
    #[must_use]
    pub const fn sample_count(&self) -> usize {
        self.len
    }

    /// Records a single inter-frame duration. Returns `true` if the interval was
    /// within the valid measurement range and stored in the rolling window.
    pub fn record_interval(&mut self, interval: std::time::Duration) -> bool {
        let ms = interval.as_secs_f32() * 1000.0;
        if !ms.is_finite() || !(MIN_FRAME_INTERVAL_MS..=MAX_FRAME_INTERVAL_MS).contains(&ms) {
            return false;
        }
        self.samples_ms[self.cursor] = ms;
        self.cursor = (self.cursor + 1) % FRAME_TIMING_WINDOW;
        if self.len < FRAME_TIMING_WINDOW {
            self.len += 1;
        }
        true
    }

    /// Records a frame timestamp. The first timestamp establishes the baseline;
    /// subsequent timestamps record their delta since the previous frame.
    pub fn record_frame_at(&mut self, now: std::time::Instant) -> bool {
        if let Some(prev) = self.last_frame_at {
            let dt = now.saturating_duration_since(prev);
            self.last_frame_at = Some(now);
            self.record_interval(dt)
        } else {
            self.last_frame_at = Some(now);
            false
        }
    }

    /// Returns `(fps, avg_frame_ms, p95_frame_ms)` across the rolling window, or
    /// `(None, None, None)` before any valid interval has been recorded.
    #[must_use]
    pub fn snapshot(&self) -> (Option<f32>, Option<f32>, Option<f32>) {
        if self.len == 0 {
            return (None, None, None);
        }
        let slice = &self.samples_ms[..self.len];
        let sum: f32 = slice.iter().copied().sum();
        let avg_ms = sum / self.len as f32;
        if !avg_ms.is_finite() || avg_ms <= 0.0 {
            return (None, None, None);
        }
        let fps = 1000.0 / avg_ms;

        let mut sorted = [0.0f32; FRAME_TIMING_WINDOW];
        sorted[..self.len].copy_from_slice(slice);
        sorted[..self.len].sort_by(f32::total_cmp);
        let p95_idx = (self.len * 95)
            .div_ceil(100)
            .saturating_sub(1)
            .min(self.len - 1);
        let p95_ms = sorted[p95_idx];

        (Some(fps), Some(avg_ms), Some(p95_ms))
    }

    /// Returns `true` when at least `min_interval` has elapsed since the previous
    /// UI publish (or immediately for the very first sample).
    pub fn should_publish(
        &mut self,
        now: std::time::Instant,
        min_interval: std::time::Duration,
    ) -> bool {
        match self.last_published_at {
            Some(prev) if now.saturating_duration_since(prev) < min_interval => false,
            _ => {
                self.last_published_at = Some(now);
                true
            }
        }
    }
}

/// Selectable model entry shown in the Quick Ask inline model picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickAskModelOption {
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub provider_label: String,
    pub model_id: String,
    pub display_name: String,
    pub is_configured: bool,
}

/// Minimum number of comparison columns enforced in Arena mode (`2..=MAX_ARENA_COLUMNS`).
pub const MIN_ARENA_COLUMNS: usize = 2;

/// Identifies which model selector opened the filterable model picker overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelPickerTarget {
    /// Active Chat model (opened from the title bar or composer model pill).
    ActiveChat,
    /// Arena comparison slot/column at 0-based index.
    ArenaSlot(usize),
}

/// Selectable model entry shown in the filterable, provider-grouped model picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPickerOption {
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub provider_label: String,
    pub model_id: String,
    pub display_name: String,
    pub is_configured: bool,
    pub status_label: &'static str,
    /// Whether prompts sent to this model produce images.
    pub supports_image_output: bool,
    /// Image input support, or `None` when unknown.
    pub supports_vision: Option<bool>,
}

/// Ephemeral state for the Spotlight-style Quick Ask overlay or dedicated window.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickAskState {
    pub prompt: String,
    /// Prompt text that `response` / `error` / `latency` / `usage` / `response_status` belong to.
    pub answered_prompt: Option<String>,
    /// Card, model, preset and parameters that `response` was requested with.
    pub answered_by: Option<Box<AnswerSource>>,
    pub response: String,
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub model_id: String,
    pub model_picker_open: bool,
    pub custom_model_selected: bool,
    pub is_streaming: bool,
    pub latency: Option<ResponseLatency>,
    pub usage: Option<TokenUsage>,
    /// Price of the answer, stored with it when it becomes a chat.
    pub pricing: Option<ReplyPricing>,
    pub response_status: Option<MessageStatus>,
    /// Request this window is waiting on. Unique only together with
    /// [`ShaleUiState::window_id`], because every window counts from 1.
    pub active_request_id: Option<u64>,
    /// Request the user stopped, whose last held-back text may still arrive.
    pub stopped_request_id: Option<u64>,
    pub next_request_id: u64,
    pub error: Option<String>,
    /// Request held until the user confirms spending past the monthly budget.
    pub pending_over_budget_confirm: Option<QuickAskPaidAction>,
}

impl QuickAskState {
    /// Clears the ephemeral in-place answer, error, latency, usage, and provenance.
    pub fn clear_answer(&mut self) {
        self.answered_prompt = None;
        self.answered_by = None;
        self.response.clear();
        self.error = None;
        self.latency = None;
        self.usage = None;
        self.pricing = None;
        self.response_status = None;
        self.stopped_request_id = None;
    }

    /// Returns `true` when `prompt` is the question that the current answer state belongs to,
    /// however far that answer got.
    #[must_use]
    pub fn was_asked(&self, prompt: &str) -> bool {
        self.answered_prompt.as_deref().map(str::trim) == Some(prompt.trim())
    }

    /// The question whose answer (finished, partial or failed) the card shows right now. The
    /// input may already hold something else, because edits do not interrupt a running answer.
    #[must_use]
    pub fn question_on_screen(&self) -> Option<&str> {
        let shows_answer = self.is_streaming
                || !self.response.trim().is_empty()
                || self.error.is_some()
                // A reply blocked before any text still shows its notice.
                || matches!(self.response_status, Some(MessageStatus::EndedEarly(_)));
        self.answered_prompt.as_deref().filter(|_| shows_answer)
    }

    /// Returns `true` only when the current response is a cleanly completed answer
    /// belonging to `prompt` (never streaming, cancelled, errored, or stale).
    #[must_use]
    pub fn has_promotable_answer_for(&self, prompt: &str) -> bool {
        let trimmed = prompt.trim();
        !trimmed.is_empty()
            && !self.is_streaming
            && self.error.is_none()
            && self.response_status == Some(MessageStatus::Complete)
            && !self.response.trim().is_empty()
            && self.was_asked(trimmed)
    }
}

impl Default for QuickAskState {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            answered_prompt: None,
            answered_by: None,
            response: String::new(),
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: DEFAULT_MODEL_ID.into(),
            model_picker_open: false,
            custom_model_selected: false,
            is_streaming: false,
            latency: None,
            usage: None,
            pricing: None,
            response_status: None,
            active_request_id: None,
            stopped_request_id: None,
            next_request_id: 1,
            error: None,
            pending_over_budget_confirm: None,
        }
    }
}

/// Default auto-dismiss duration for `Info` and `Success` toasts (4 seconds).
pub const TOAST_INFO_DURATION_MS: u64 = 4_000;
/// Default auto-dismiss duration for `Warning` toasts (8 seconds).
pub const TOAST_WARNING_DURATION_MS: u64 = 8_000;
/// Default auto-dismiss duration for `Error` toasts (15 seconds).
pub const TOAST_ERROR_DURATION_MS: u64 = 15_000;
/// Fallback timeout for in-progress keyed toasts (e.g. model refresh) if no resolution arrives.
pub const TOAST_PROGRESS_DURATION_MS: u64 = 15_000;

/// Toast key prefix of startup notices whose dismissal is recorded.
const ACKNOWLEDGED_NOTICE_KEY_PREFIX: &str = "acknowledged-startup-notice:";
/// Key prefix of startup notices that need no acknowledgement.
const STARTUP_NOTICE_KEY_PREFIX: &str = "startup-notice:";

/// Correlation key of the sticky notice that knowledge excerpts leave this device.
const KNOWLEDGE_DISCLOSURE_TOAST_KEY: &str = "knowledge-disclosure";

/// Returns the default auto-dismiss duration in milliseconds for a notification level.
#[must_use]
pub const fn default_toast_duration_ms(level: NotificationLevel) -> u64 {
    match level {
        NotificationLevel::Info | NotificationLevel::Success => TOAST_INFO_DURATION_MS,
        NotificationLevel::Warning => TOAST_WARNING_DURATION_MS,
        NotificationLevel::Error => TOAST_ERROR_DURATION_MS,
    }
}

/// Correlation key of the toast that shows how far a chat import is.
const IMPORT_PROGRESS_TOAST_KEY: &str = "import-progress";

/// Whether the engine sent this notification while an import is running.
fn is_import_progress_title(title: &str) -> bool {
    title.starts_with("Importing ") && title.ends_with(" Export")
}

/// Whether the engine sent this notification at the end of a chat import.
fn is_import_result_title(title: &str) -> bool {
    matches!(
        title.strip_prefix("ChatGPT ").unwrap_or(title),
        "Import Complete" | "Import Cancelled" | "Import Failed"
    )
}

/// Transient toast notification displayed in the floating notification stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastMessage {
    pub id: u64,
    /// Optional correlation key for progress toasts that resolve/replace in place.
    pub key: Option<String>,
    pub level: NotificationLevel,
    pub title: String,
    pub message: String,
    /// Number of coalesced identical occurrences (`1` for a single toast).
    pub count: usize,
    /// Remaining auto-dismiss time in milliseconds (`None` = sticky until dismissed).
    pub remaining_ms: Option<u64>,
    /// Whether the auto-dismiss timer is currently paused (e.g. while hovered).
    pub paused: bool,
    /// What the toast is about, if it has a button that leads there.
    pub opens: Option<ActivitySource>,
}

impl ToastMessage {
    fn is_startup_notice(&self) -> bool {
        self.key.as_deref().is_some_and(|key| {
            key.starts_with(ACKNOWLEDGED_NOTICE_KEY_PREFIX)
                || key.starts_with(STARTUP_NOTICE_KEY_PREFIX)
        })
    }
}

/// Unsent composer contents set aside while Edit & Branch borrows the shared composer.
#[derive(Debug, Clone, Default)]
struct ComposerDraft {
    text: String,
    attachments: Vec<Attachment>,
    /// See [`ShaleUiState::composer_draft_model`].
    model: Option<ModelSelection>,
    /// `@url` pages still loading for this draft; see [`ShaleUiState::pending_url_fetches`].
    pending_url_fetches: Vec<String>,
    /// MCP requests made for this draft whose replies have not arrived yet.
    pending_mcp_requests: Vec<PendingMcpRequest>,
    /// Images still being converted; see [`ShaleUiState::pending_image_conversions`].
    pending_image_conversions: Vec<AttachmentId>,
}

/// The reply whose rating note is being written in this window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RatingNoteEditor {
    pub reply: RatedReply,
    /// Verdict the note is saved with. Follows changes made in other windows.
    pub thumb: Thumb,
}

/// Side effects requested by [`ShaleUiState::apply_core_event`] for the view layer.
#[derive(Debug, Default)]
pub struct CoreEventEffect {
    pub reset_scroller: Option<usize>,
    /// True when the active conversation changed to a different thread or was closed/deleted,
    /// signaling the view layer to clear per-conversation render and preview caches.
    pub conversation_changed: bool,
    pub remeasure_row: Option<usize>,
    /// Additional active-timeline row indices to remeasure alongside [`Self::remeasure_row`]
    /// (for example when bounded citation eviction removes an earlier active row's citations
    /// while adding citations to an incoming row).
    pub extra_remeasure_rows: Vec<usize>,
    pub scroll_to_end: bool,
    pub scroll_to_row: Option<usize>,
    /// Message on an inactive branch that the view must ask the engine to reveal.
    pub reveal_message: Option<(ConversationId, MessageId)>,
    pub imported_theme: Option<ShaleThemeTokens>,
    pub apply_preferences_theme: bool,
    pub sync_send_mode: Option<SendMode>,
    pub sync_monthly_budget: Option<f64>,
    pub sync_knowledge_embeddings: bool,
    pub sync_web_search: bool,
    pub sync_voice: bool,
    /// Transcript to insert into the composer draft.
    pub insert_dictation: Option<String>,
    pub sync_provider_urls: bool,
    pub sync_provider_prices: bool,
    pub sync_secret_store_placeholders: bool,
    pub sync_model_params: bool,
    /// Save the preferences, because a provider that an earlier version stored turned out
    /// to be unreliable. Without this a restart would trust the stored ID again.
    pub persist_preferences: bool,
    /// A preset that this window could not save. Its text belongs back in the preset editor.
    pub unsaved_preset: Option<AssistantPreset>,
    /// Entry of [`ShaleUiState::failed_sends`] the view may put back into the composer, provided
    /// the composer (whose text only the view can read) is still empty.
    pub restore_failed_send: Option<u64>,
    /// Folder choices made before the conversation existed, to persist for it now.
    pub persist_knowledge_overrides: Option<(ConversationId, HashMap<String, bool>)>,
    pub open_quick_ask: bool,
    /// The open conversation changed in storage and must be loaded again.
    pub reload_conversation: Option<ConversationId>,
    /// Send [`ShaleUiState::repeat_global_search`], whose results can now be complete.
    pub repeat_global_search: bool,
    /// Text the composer must show because the event ended Edit & Branch mode. The matching
    /// attachments are already back in [`ShaleUiState::composer_attachments`].
    pub restore_composer_text: Option<String>,
    /// Arena prompt of this window that the engine did not send and that belongs back in the
    /// Arena composer.
    pub returned_arena_prompt: Option<String>,
    /// News for a user who may be looking elsewhere.
    pub activity: Option<ActivityEvent>,
}

/// One tool of an MCP server as listed in Settings, with its approval setting.
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolPermission {
    pub name: String,
    /// Title and hints as the server reports them, unverified.
    pub title: Option<String>,
    pub hints: Vec<McpToolHint>,
    /// The [`McpToolSpec::approval_binding`] that the row stands for, or `None`
    /// while the server does not offer the tool. A grant is given for this value,
    /// not for whatever the server offers at the time of the click.
    pub definition: Option<serde_json::Value>,
    pub always_allowed: bool,
    /// The tool asks again, but its grant is still on disk, because removing it
    /// failed. It can come back after a restart.
    pub is_revocation_unsaved: bool,
}

impl CoreEventEffect {
    /// Records an active-timeline row index that needs height remeasurement.
    ///
    /// The first row populates [`Self::remeasure_row`] to keep single-row hot paths
    /// allocation-free; any subsequent distinct rows are appended to
    /// [`Self::extra_remeasure_rows`].
    pub fn push_remeasure_row(&mut self, row_ix: usize) {
        match self.remeasure_row {
            None => self.remeasure_row = Some(row_ix),
            Some(existing) if existing == row_ix => {}
            Some(_) => {
                if !self.extra_remeasure_rows.contains(&row_ix) {
                    self.extra_remeasure_rows.push(row_ix);
                }
            }
        }
    }

    /// Returns all distinct row indices requested for height remeasurement.
    #[must_use]
    pub fn remeasure_rows(&self) -> Vec<usize> {
        let mut rows = Vec::with_capacity(
            usize::from(self.remeasure_row.is_some()) + self.extra_remeasure_rows.len(),
        );
        if let Some(row) = self.remeasure_row {
            rows.push(row);
        }
        for &row in &self.extra_remeasure_rows {
            if !rows.contains(&row) {
                rows.push(row);
            }
        }
        rows
    }
}

/// Which text field of a message an In-Chat Find occurrence belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InChatFindField {
    /// The message's collapsible reasoning block (`Message::reasoning`).
    Reasoning,
    /// The message's primary body (`Message::content`).
    Content,
}

/// A single case-insensitive occurrence matched by In-Chat Find.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InChatFindMatch {
    /// Row index in the active branch path (`active_messages()`).
    pub row_ix: usize,
    /// Stable message identifier for the matching row.
    pub message_id: MessageId,
    /// Whether the occurrence lives in `reasoning` or `content`.
    pub field: InChatFindField,
    /// Inclusive UTF-8 start byte offset in the original field string.
    pub start: usize,
    /// Exclusive UTF-8 end byte offset in the original field string.
    pub end: usize,
}

impl InChatFindMatch {
    /// Returns the half-open byte range `start..end` in the original field string.
    #[must_use]
    pub const fn byte_range(&self) -> Range<usize> {
        self.start..self.end
    }
}

/// Running total of the images in the composer, as shown next to their chips. The count is zero
/// for a message without images that comes after too many of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComposerImageTotal {
    pub count: usize,
    pub size_bytes: u64,
    /// Whether the oldest images of the conversation will be left out of the next request.
    pub is_over_limit: bool,
}

/// Precomputed per-row metadata for a single node on the active conversation path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivePathNode {
    /// Stable message identifier for this row.
    pub message_id: MessageId,
    /// Zero-based index of this message among its siblings under the same parent.
    pub sibling_index: usize,
    /// Total number of siblings under the same parent (`>= 1` when present in the tree).
    pub sibling_count: usize,
    /// Preceding sibling ID when `sibling_index > 0`.
    pub prev_sibling_id: Option<MessageId>,
    /// Following sibling ID when `sibling_index + 1 < sibling_count`.
    pub next_sibling_id: Option<MessageId>,
}

/// Cached root-to-active-leaf path and derived per-thread render metadata.
///
/// Recomputed once per tree update, branch switch, or tool-call approval change
/// so frame rendering performs `O(1)` lookups with zero per-row path walks or
/// sibling `Vec` allocations.
#[derive(Debug, Clone, Default)]
struct ActivePathCache {
    valid: bool,
    conversation_id: Option<ConversationId>,
    active_leaf: Option<MessageId>,
    tree_len: usize,
    nodes: Vec<ActivePathNode>,
    row_index_by_id: HashMap<MessageId, usize>,
    first_branched_row: Option<usize>,
    first_pending_tool_call: Option<(MessageId, ToolCallId)>,
    active_usage: TokenUsage,
    active_cost_usd: f64,
    active_unknown_costs: usize,
    /// Estimate of the path without [`Self::history_images`].
    history_tokens: usize,
    /// Images on the path that are sent as pixels. Their cost depends on the selected model.
    history_images: Vec<AttachmentId>,
    /// For each row, the images of all messages above it, and one more entry for all rows.
    images_before_row: Vec<ImageUsage>,
    /// Message last known to be generating anywhere in the tree, on or off the active path.
    /// Readers must re-check its status, which changes in place without a rebuild.
    generating_message_id: Option<MessageId>,
    /// Row whose sibling group contains the generating branch, when that branch is not the
    /// one being viewed.
    generating_branch_row: Option<usize>,
    streaming_tokens: Option<StreamingTokenEstimate>,
    streaming_token_scans: u64,
    rebuild_count: u64,
}

/// Running token estimate of the message currently receiving stream deltas, so each delta
/// updates [`ActivePathCache::history_tokens`] in `O(|delta|)` instead of rescanning the message.
#[derive(Debug, Clone, Copy)]
struct StreamingTokenEstimate {
    message_id: MessageId,
    content: TokenEstimator,
    reasoning: TokenEstimator,
}

impl StreamingTokenEstimate {
    fn scan(msg: &Message) -> Self {
        Self {
            message_id: msg.id,
            content: TokenEstimator::from_text(&msg.content),
            reasoning: TokenEstimator::from_text(msg.reasoning.as_deref().unwrap_or_default()),
        }
    }

    /// Whether this estimate still describes `msg`. The length checks catch text added or
    /// removed outside the delta path (`active_tree` is public) without rescanning it.
    fn matches(&self, msg: &Message) -> bool {
        self.message_id == msg.id
            && msg.status == MessageStatus::Streaming
            && self.content.byte_len() == msg.content.len()
            && self.reasoning.byte_len() == msg.reasoning.as_deref().map_or(0, str::len)
    }

    fn tokens(&self) -> usize {
        self.content
            .tokens()
            .saturating_add(self.reasoning.tokens())
    }
}

impl ActivePathCache {
    /// Records `message_id` as generating and, if it is off the active path, finds the row
    /// where its branch leaves the path by walking up its ancestors in `O(depth)` time.
    fn track_generating_message(&mut self, tree: &ConversationTree, message_id: MessageId) {
        self.generating_message_id = Some(message_id);
        self.generating_branch_row = None;
        if self.row_index_by_id.contains_key(&message_id) {
            return;
        }
        let mut cursor = message_id;
        for _ in 0..tree.len() {
            let Some(msg) = tree.get(cursor) else {
                return;
            };
            let sibling_row = match msg.parent_id {
                // A different root: the branches split at the first row.
                None => Some(0),
                Some(parent_id) => self.row_index_by_id.get(&parent_id).map(|row| row + 1),
            };
            if let Some(row) = sibling_row {
                self.generating_branch_row = (row < self.nodes.len()).then_some(row);
                return;
            }
            let Some(parent_id) = msg.parent_id else {
                return;
            };
            cursor = parent_id;
        }
    }

    /// Appends a stream delta to `msg`, an active-path message already counted in
    /// `history_tokens`, and applies the resulting token change.
    ///
    /// The first delta scans the existing message once; later ones only scan the delta.
    fn append_stream_delta(
        &mut self,
        msg: &mut Message,
        text_delta: &str,
        reasoning_delta: Option<&str>,
    ) {
        let mut estimate = match self.streaming_tokens.take() {
            Some(estimate) if estimate.matches(msg) => estimate,
            _ => {
                self.streaming_token_scans = self.streaming_token_scans.saturating_add(1);
                // Entering `Streaming` can itself change the estimate, because reasoning
                // only counts while a message is in flight.
                let before = estimate_message_tokens(msg);
                msg.status = MessageStatus::Streaming;
                self.replace_history_tokens(before, estimate_message_tokens(msg));
                StreamingTokenEstimate::scan(msg)
            }
        };

        let before = estimate.tokens();
        append_delta_text(msg, text_delta, reasoning_delta);
        estimate.content.push_str(text_delta);
        estimate
            .reasoning
            .push_str(reasoning_delta.unwrap_or_default());
        self.replace_history_tokens(before, estimate.tokens());
        self.streaming_tokens = Some(estimate);
    }

    fn replace_history_tokens(&mut self, before: usize, after: usize) {
        self.history_tokens = self
            .history_tokens
            .saturating_sub(before)
            .saturating_add(after);
    }

    fn is_fresh_for(&self, tree: Option<&ConversationTree>) -> bool {
        if !self.valid {
            return false;
        }
        match tree {
            None => {
                self.conversation_id.is_none() && self.active_leaf.is_none() && self.tree_len == 0
            }
            Some(t) => {
                self.conversation_id == Some(t.conversation().id)
                    && self.active_leaf == t.conversation().active_leaf
                    && self.tree_len == t.len()
            }
        }
    }

    fn rebuild_from(&mut self, tree: Option<&ConversationTree>) {
        self.nodes.clear();
        self.row_index_by_id.clear();
        self.first_branched_row = None;
        self.first_pending_tool_call = None;
        self.active_usage = TokenUsage::default();
        self.active_cost_usd = 0.0;
        self.active_unknown_costs = 0;
        self.history_tokens = 0;
        self.history_images.clear();
        self.images_before_row.clear();
        self.images_before_row.push(ImageUsage::default());
        self.generating_message_id = None;
        self.generating_branch_row = None;
        self.streaming_tokens = None;

        match tree {
            None => {
                self.conversation_id = None;
                self.active_leaf = None;
                self.tree_len = 0;
            }
            Some(t) => {
                self.conversation_id = Some(t.conversation().id);
                self.active_leaf = t.conversation().active_leaf;
                self.tree_len = t.len();

                let (usage, cost_usd) = t.active_path_usage_and_cost();
                self.active_usage = usage;
                self.active_cost_usd = cost_usd;
                self.active_unknown_costs = t.active_path_unknown_costs();

                let path = t.current_active_path();
                self.nodes.reserve(path.len());
                self.row_index_by_id.reserve(path.len());

                for (ix, msg) in path.into_iter().enumerate() {
                    self.history_tokens = self
                        .history_tokens
                        .saturating_add(estimate_message_tokens_without_images(msg));
                    self.history_images.extend(
                        msg.attachments
                            .iter()
                            .filter(|attachment| inline_image_data(attachment).is_some())
                            .map(|attachment| attachment.id),
                    );
                    // Images of other roles are never sent.
                    let sent_images = msg
                        .attachments
                        .iter()
                        .filter(|_| msg.role == Role::User)
                        .map(ImageUsage::of)
                        .fold(self.images_before_row[ix], ImageUsage::plus);
                    self.images_before_row.push(sent_images);
                    let (sibling_index, sibling_count, siblings) = t.sibling_slice(msg.id);
                    let prev_sibling_id = sibling_index
                        .checked_sub(1)
                        .and_then(|prev_ix| siblings.get(prev_ix).copied());
                    let next_sibling_id = siblings.get(sibling_index + 1).copied();

                    if self.first_branched_row.is_none() && sibling_count > 1 {
                        self.first_branched_row = Some(ix);
                    }
                    if self.first_pending_tool_call.is_none()
                        && let Some(tc) = msg
                            .tool_calls
                            .iter()
                            .find(|tc| tc.approval == shale_core::ToolApprovalState::Pending)
                    {
                        self.first_pending_tool_call = Some((msg.id, tc.id));
                    }

                    self.nodes.push(ActivePathNode {
                        message_id: msg.id,
                        sibling_index,
                        sibling_count,
                        prev_sibling_id,
                        next_sibling_id,
                    });
                    self.row_index_by_id.insert(msg.id, ix);
                }

                // The engine runs at most one stream per conversation, so the newest
                // in-progress message is the live one.
                if let Some(generating) = t
                    .all_messages()
                    .filter(|msg| msg.status.is_in_progress())
                    .max_by_key(|msg| msg.created_at)
                {
                    self.track_generating_message(t, generating.id);
                }
            }
        }

        let target_cap = self.nodes.len().max(64);
        if self.nodes.capacity() > target_cap.saturating_mul(4) {
            self.nodes.shrink_to(target_cap);
        }
        if self.row_index_by_id.capacity() > target_cap.saturating_mul(4) {
            self.row_index_by_id.shrink_to(target_cap);
        }

        self.valid = true;
        self.rebuild_count = self.rebuild_count.saturating_add(1);
    }
}

/// Appends streamed text to `msg` and marks it as streaming.
fn append_delta_text(msg: &mut Message, text_delta: &str, reasoning_delta: Option<&str>) {
    msg.content.push_str(text_delta);
    if let Some(reasoning_delta) = reasoning_delta {
        msg.reasoning
            .get_or_insert_with(String::new)
            .push_str(reasoning_delta);
    }
    msg.status = MessageStatus::Streaming;
}

/// Cached immutable `Arc<str>` snapshots for a single Arena column so repeated frames
/// share text buffers with GPUI `SharedString` / `TextView` in O(1) without deep-cloning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ArenaColumnTextEntry {
    content: Arc<str>,
    model_id: Arc<str>,
    content_dirty: bool,
    model_dirty: bool,
    content_len: usize,
    model_len: usize,
}

/// Per-session cache of immutable `Arc<str>` snapshots for [`ArenaSession`] prompt and columns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ArenaTextCache {
    session_id: Option<ArenaSessionId>,
    prompt: Arc<str>,
    prompt_dirty: bool,
    prompt_len: usize,
    columns: Vec<ArenaColumnTextEntry>,
    content_allocations: u64,
    prompt_allocations: u64,
}

impl ArenaTextCache {
    fn clear(&mut self) {
        self.session_id = None;
        self.prompt = Arc::from("");
        self.prompt_dirty = false;
        self.prompt_len = 0;
        self.columns.clear();
    }

    fn sync_session_header(&mut self, session: &ArenaSession) {
        if self.session_id != Some(session.id) {
            self.session_id = Some(session.id);
            self.prompt_dirty = true;
            self.columns.clear();
        }
        if self.columns.len() != session.columns.len() {
            let old_len = self.columns.len();
            self.columns
                .resize_with(session.columns.len(), || ArenaColumnTextEntry {
                    content: Arc::from(""),
                    model_id: Arc::from(""),
                    content_dirty: true,
                    model_dirty: true,
                    content_len: 0,
                    model_len: 0,
                });
            if session.columns.len() < old_len {
                // Columns were removed/replaced; mark remaining entries dirty to stay consistent.
                for entry in &mut self.columns {
                    entry.content_dirty = true;
                    entry.model_dirty = true;
                }
            }
        }
    }
}

/// Maximum number of message body `Arc<str>` snapshots retained per active conversation.
/// Keeps visible and recently-scrolled rows zero-copy on 10k-message threads while bounding RSS.
const MAX_CACHED_MESSAGE_TEXTS: usize = 256;

/// Cached immutable `Arc<str>` snapshot for a single thread message body so repeated
/// frames pass `SharedString` to `TextView::markdown` in O(1) without deep-cloning
/// `Message::content` and hit `TextViewState::set_element_text`'s pointer-equality fast path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MessageTextEntry {
    content: Arc<str>,
    content_len: usize,
    content_ptr: usize,
    dirty: bool,
    /// Counts for `content`, computed when first requested and dropped when it changes.
    counts: Option<MessageTextCounts>,
    /// Artifacts in `content`, extracted when first requested and dropped when it changes.
    artifacts: Option<Arc<[ArtifactRevision]>>,
}

/// Word and estimated token counts of one message body, shown in its hover badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MessageTextCounts {
    pub(crate) words: usize,
    pub(crate) tokens: usize,
}

/// Bounded per-conversation cache of immutable `Arc<str>` snapshots for thread messages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MessageTextCache {
    conversation_id: Option<ConversationId>,
    entries: HashMap<MessageId, MessageTextEntry>,
    order: VecDeque<MessageId>,
    allocations: u64,
    count_scans: u64,
    artifact_scans: u64,
}

impl MessageTextCache {
    fn clear(&mut self) {
        self.conversation_id = None;
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.order.clear();
        self.order.shrink_to_fit();
    }

    fn sync_conversation(&mut self, conv_id: Option<ConversationId>) {
        if self.conversation_id != conv_id {
            self.entries.clear();
            self.order.clear();
            self.conversation_id = conv_id;
        }
    }

    fn mark_dirty(&mut self, msg_id: MessageId) {
        if let Some(entry) = self.entries.get_mut(&msg_id) {
            entry.dirty = true;
        }
    }

    fn get_or_insert(
        &mut self,
        conv_id: Option<ConversationId>,
        msg_id: MessageId,
        content: &str,
    ) -> Arc<str> {
        self.sync_conversation(conv_id);
        let ptr = content.as_ptr() as usize;
        let len = content.len();

        if let Some(entry) = self.entries.get_mut(&msg_id) {
            if !entry.dirty && entry.content_len == len && entry.content_ptr == ptr {
                return Arc::clone(&entry.content);
            }
            entry.content = Arc::from(content);
            entry.content_len = len;
            entry.content_ptr = ptr;
            entry.dirty = false;
            entry.counts = None;
            entry.artifacts = None;
            self.allocations = self.allocations.saturating_add(1);
            return Arc::clone(&entry.content);
        }

        while self.entries.len() >= MAX_CACHED_MESSAGE_TEXTS {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&evicted);
        }

        let shared: Arc<str> = Arc::from(content);
        self.entries.insert(
            msg_id,
            MessageTextEntry {
                content: Arc::clone(&shared),
                content_len: len,
                content_ptr: ptr,
                dirty: false,
                counts: None,
                artifacts: None,
            },
        );
        self.order.push_back(msg_id);
        self.allocations = self.allocations.saturating_add(1);
        shared
    }

    fn counts(
        &mut self,
        conv_id: Option<ConversationId>,
        msg_id: MessageId,
        content: &str,
    ) -> MessageTextCounts {
        // Refreshes the entry first, which drops counts of outdated text.
        self.get_or_insert(conv_id, msg_id, content);
        let cached = self.entries.get(&msg_id).and_then(|entry| entry.counts);
        if let Some(counts) = cached {
            return counts;
        }
        let counts = MessageTextCounts {
            words: word_count(content),
            tokens: estimate_tokens(content),
        };
        self.count_scans = self.count_scans.saturating_add(1);
        if let Some(entry) = self.entries.get_mut(&msg_id) {
            entry.counts = Some(counts);
        }
        counts
    }

    fn artifacts(
        &mut self,
        conv_id: Option<ConversationId>,
        message: &Message,
    ) -> Arc<[ArtifactRevision]> {
        // Refreshes the entry first, which drops artifacts of outdated text.
        self.get_or_insert(conv_id, message.id, &message.content);
        let cached = self
            .entries
            .get(&message.id)
            .and_then(|entry| entry.artifacts.clone());
        if let Some(artifacts) = cached {
            return artifacts;
        }
        let artifacts: Arc<[ArtifactRevision]> =
            shale_core::extract_message_artifacts(message).into();
        self.artifact_scans = self.artifact_scans.saturating_add(1);
        if let Some(entry) = self.entries.get_mut(&message.id) {
            entry.artifacts = Some(Arc::clone(&artifacts));
        }
        artifacts
    }
}

/// Heading of a group of conversations in the sidebar.
///
/// Everything but [`Self::Pinned`] is chosen by the calendar day of the last update in the
/// user's time zone, not by the hours elapsed since then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarSection {
    Pinned,
    Today,
    Yesterday,
    /// Two to seven calendar days ago.
    Previous7Days,
    /// Eight to thirty calendar days ago.
    Previous30Days,
    /// Older than that, one section per calendar month, identified by its first day.
    Month(NaiveDate),
}

impl SidebarSection {
    /// Section for a conversation last updated on `day`, seen on `today` (both local dates).
    ///
    /// Comparing dates keeps days with 23 or 25 hours correct. A day in the future, which a
    /// corrected clock can leave behind, counts as today.
    fn for_day(day: NaiveDate, today: NaiveDate) -> Self {
        match today.signed_duration_since(day).num_days() {
            i64::MIN..=0 => Self::Today,
            1 => Self::Yesterday,
            2..=7 => Self::Previous7Days,
            8..=30 => Self::Previous30Days,
            _ => Self::Month(day.with_day(1).unwrap_or(day)),
        }
    }

    /// Sort key that lists newer sections first.
    fn display_order(self) -> (u8, i32) {
        match self {
            Self::Pinned => (0, 0),
            Self::Today => (1, 0),
            Self::Yesterday => (2, 0),
            Self::Previous7Days => (3, 0),
            Self::Previous30Days => (4, 0),
            Self::Month(first_day) => (5, -first_day.num_days_from_ce()),
        }
    }

    /// Heading text, for example `"YESTERDAY"` or `"OCTOBER 2026"`.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Pinned => "PINNED".into(),
            Self::Today => "TODAY".into(),
            Self::Yesterday => "YESTERDAY".into(),
            Self::Previous7Days => "PREVIOUS 7 DAYS".into(),
            Self::Previous30Days => "PREVIOUS 30 DAYS".into(),
            Self::Month(first_day) => first_day.format("%B %Y").to_string().to_uppercase(),
        }
    }
}

/// The local calendar day that the sidebar sections were computed for.
///
/// The UTC offset is part of it, so a changed time zone regroups the list even when the date
/// stays the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LocalDay {
    date: NaiveDate,
    utc_offset: FixedOffset,
}

impl LocalDay {
    fn containing<Tz: TimeZone>(now: &DateTime<Tz>) -> Self {
        Self {
            date: now.date_naive(),
            utc_offset: now.offset().fix(),
        }
    }
}

/// Returns the instant at which the next calendar day starts in the time zone of `now`.
///
/// Where a clock change skips midnight, the day starts at the first local time that exists.
pub(crate) fn next_local_day_start<Tz: TimeZone>(now: &DateTime<Tz>) -> DateTime<Utc> {
    const PROBE_MINUTES: i64 = 15;
    // Two days, because a zone that crosses the date line can skip a whole day.
    const PROBES: i64 = 2 * 24 * 60 / PROBE_MINUTES;
    let now_utc = now.with_timezone(&Utc);
    let zone = now.timezone();
    let next_midnight = now.date_naive().and_time(NaiveTime::MIN) + Duration::days(1);
    (0..=PROBES)
        .filter_map(|probe| {
            zone.from_local_datetime(&(next_midnight + Duration::minutes(PROBE_MINUTES * probe)))
                .earliest()
        })
        .map(|start| start.with_timezone(&Utc))
        .find(|start| *start > now_utc)
        .unwrap_or(now_utc + Duration::days(1))
}

/// Sidebar row that holds the keyboard focus, identified by what it shows.
///
/// A position would silently point at another row once the list is reordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarFocusTarget {
    Conversation(ConversationId),
    Folder(FolderId),
}

/// A single flattened display row in the virtualized sidebar list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarDisplayRow {
    /// Inline input row when creating a new folder.
    CreateFolderInput,
    /// Heading above pinned conversations or above one date section.
    SectionHeader(SidebarSection),
    /// `"FOLDERS"` section heading with the `+` add-folder button.
    FoldersHeader,
    /// Folder row with its index in `folders`, ID, name, item count, and collapsed flag.
    Folder {
        folder_index: usize,
        folder_id: FolderId,
        name: String,
        item_count: usize,
        collapsed: bool,
    },
    /// Conversation row with its index in `conversations`, position among the visible
    /// conversations, recency flag, and folder-indentation flag. The age label is not cached
    /// here, because it depends on the time of the render.
    Conversation {
        conversation_index: usize,
        conversation_id: ConversationId,
        flat_index: usize,
        is_today: bool,
        in_folder: bool,
    },
}

/// Why the sidebar has no conversation to list, so the view can explain the gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarEmptyState {
    /// The profile has no conversations yet.
    NoConversations,
    /// Conversations exist, but the sidebar filter matches none of their titles.
    NoMatches,
}

/// Cached grouped/filtered sidebar display rows and visible conversation IDs.
///
/// Keyed by [`ShaleUiState::sidebar_generation`], the local day, and cheap structural guards so
/// streaming token deltas never re-lowercase titles or regroup thousands of conversations.
#[derive(Debug, Clone, Default)]
struct SidebarCache {
    valid: bool,
    generation: u64,
    day: Option<LocalDay>,
    conversations_len: usize,
    folders_len: usize,
    collapsed_folders_len: usize,
    creating_folder: bool,
    search_query: String,
    rows: Arc<Vec<SidebarDisplayRow>>,
    visible_conversation_ids: Vec<ConversationId>,
    /// Conversations that pass the filter, including those inside collapsed folders.
    matched_conversation_count: usize,
    /// Rows that the arrow keys visit, in display order, with their index in `rows`.
    focus_targets: Vec<(SidebarFocusTarget, usize)>,
    /// Folder of each conversation that is listed in one. Pinned ones are listed outside.
    folder_by_conversation: HashMap<ConversationId, FolderId>,
    rebuild_count: u64,
}

impl SidebarCache {
    fn is_fresh_for(&self, state: &ShaleUiState, day: LocalDay) -> bool {
        self.valid
            && self.day == Some(day)
            && self.generation == state.sidebar_generation
            && self.conversations_len == state.conversations.len()
            && self.folders_len == state.folders.len()
            && self.collapsed_folders_len == state.collapsed_folders.len()
            && self.creating_folder == state.creating_folder
            && self.search_query == state.sidebar_search_query
    }

    /// Regroups the sidebar for the calendar day and time zone of `now`.
    fn rebuild_from<Tz: TimeZone>(&mut self, state: &ShaleUiState, now: &DateTime<Tz>) {
        let query = state.sidebar_search_query.trim().to_lowercase();
        let searching = state.is_sidebar_search_active();
        let zone = now.timezone();
        let today = now.date_naive();

        let mut pinned: Vec<usize> = Vec::new();
        let mut foldered: HashMap<FolderId, Vec<usize>> = HashMap::new();
        let mut dated: Vec<(SidebarSection, usize)> = Vec::new();
        let mut matched_conversation_count = 0usize;

        for (conv_idx, conv) in state.conversations.iter().enumerate() {
            if !query.is_empty() && !conv.title.to_lowercase().contains(&query) {
                continue;
            }
            matched_conversation_count += 1;
            if conv.pinned {
                pinned.push(conv_idx);
            } else if let Some(fid) = conv.folder_id {
                foldered.entry(fid).or_default().push(conv_idx);
            } else {
                let updated_day = conv.updated_at.with_timezone(&zone).date_naive();
                dated.push((SidebarSection::for_day(updated_day, today), conv_idx));
            }
        }
        // Stable, so each section keeps the order of `conversations`.
        dated.sort_by_key(|(section, _)| section.display_order());

        let mut rows = Vec::with_capacity(state.conversations.len() + state.folders.len() + 6);
        let mut visible_ids = Vec::with_capacity(state.conversations.len());
        let mut focus_targets = Vec::with_capacity(state.conversations.len() + state.folders.len());

        let push_conv = |rows: &mut Vec<SidebarDisplayRow>,
                         visible_ids: &mut Vec<ConversationId>,
                         focus_targets: &mut Vec<(SidebarFocusTarget, usize)>,
                         conv_idx: usize,
                         is_today: bool,
                         in_folder: bool| {
            let conv = &state.conversations[conv_idx];
            let flat_index = visible_ids.len();
            visible_ids.push(conv.id);
            focus_targets.push((SidebarFocusTarget::Conversation(conv.id), rows.len()));
            rows.push(SidebarDisplayRow::Conversation {
                conversation_index: conv_idx,
                conversation_id: conv.id,
                flat_index,
                is_today,
                in_folder,
            });
        };

        if state.creating_folder {
            rows.push(SidebarDisplayRow::CreateFolderInput);
        }

        if !pinned.is_empty() {
            rows.push(SidebarDisplayRow::SectionHeader(SidebarSection::Pinned));
            for conv_idx in pinned {
                push_conv(
                    &mut rows,
                    &mut visible_ids,
                    &mut focus_targets,
                    conv_idx,
                    true,
                    false,
                );
            }
        }

        // A search lists results: folders without a match are left out, and the others are shown
        // open. `collapsed_folders` is not touched, so ending the search restores the folders.
        let is_listed = |folder: &Folder| !searching || foldered.contains_key(&folder.id);
        if state.folders.iter().any(is_listed) {
            rows.push(SidebarDisplayRow::FoldersHeader);
            for (folder_index, folder) in state.folders.iter().enumerate() {
                if !is_listed(folder) {
                    continue;
                }
                let items = foldered.get(&folder.id).map(Vec::as_slice).unwrap_or(&[]);
                let collapsed = !searching && state.collapsed_folders.contains(&folder.id);
                // Folders cannot be toggled during a search, so the arrow keys go from match
                // to match.
                if !searching {
                    focus_targets.push((SidebarFocusTarget::Folder(folder.id), rows.len()));
                }
                rows.push(SidebarDisplayRow::Folder {
                    folder_index,
                    folder_id: folder.id,
                    name: folder.name.clone(),
                    item_count: items.len(),
                    collapsed,
                });
                if !collapsed {
                    for &conv_idx in items {
                        push_conv(
                            &mut rows,
                            &mut visible_ids,
                            &mut focus_targets,
                            conv_idx,
                            true,
                            true,
                        );
                    }
                }
            }
        }

        let mut open_section = None;
        for (section, conv_idx) in dated {
            if open_section != Some(section) {
                rows.push(SidebarDisplayRow::SectionHeader(section));
                open_section = Some(section);
            }
            push_conv(
                &mut rows,
                &mut visible_ids,
                &mut focus_targets,
                conv_idx,
                section == SidebarSection::Today,
                false,
            );
        }

        self.valid = true;
        self.day = Some(LocalDay::containing(now));
        self.generation = state.sidebar_generation;
        self.conversations_len = state.conversations.len();
        self.folders_len = state.folders.len();
        self.collapsed_folders_len = state.collapsed_folders.len();
        self.creating_folder = state.creating_folder;
        self.search_query = state.sidebar_search_query.clone();
        self.rows = Arc::new(rows);
        self.visible_conversation_ids = visible_ids;
        self.matched_conversation_count = matched_conversation_count;
        self.focus_targets = focus_targets;
        self.folder_by_conversation = state
            .conversations
            .iter()
            .filter(|conv| !conv.pinned)
            .filter_map(|conv| Some((conv.id, conv.folder_id?)))
            .collect();
        self.rebuild_count = self.rebuild_count.saturating_add(1);
    }
}

/// Cached whole-tree branch-map topology for the right Inspector panel.
///
/// Holds one row per message at every conversation size, so no turn or fork is ever
/// left out; the Inspector virtualizes the rows and resolves preview text only for the
/// visible ones. Keyed by [`ShaleUiState::branch_map_generation`] and active-tree
/// identity so streaming token deltas do not walk the tree every frame.
#[derive(Debug, Clone, Default)]
struct BranchMapCache {
    valid: bool,
    generation: u64,
    conversation_id: Option<ConversationId>,
    active_leaf: Option<MessageId>,
    tree_len: usize,
    rows: Arc<Vec<BranchMapRow>>,
    active_leaf_row: Option<usize>,
    fork_count: usize,
    rebuild_count: u64,
}

impl BranchMapCache {
    fn clear(&mut self) {
        self.valid = false;
        self.conversation_id = None;
        self.active_leaf = None;
        self.tree_len = 0;
        self.rows = Arc::new(Vec::new());
        self.active_leaf_row = None;
        self.fork_count = 0;
    }

    fn is_fresh_for(&self, state: &ShaleUiState) -> bool {
        if !self.valid || self.generation != state.branch_map_generation {
            return false;
        }
        match state.active_tree.as_ref() {
            None => {
                self.conversation_id.is_none() && self.active_leaf.is_none() && self.tree_len == 0
            }
            Some(t) => {
                self.conversation_id == Some(t.conversation().id)
                    && self.active_leaf == t.conversation().active_leaf
                    && self.tree_len == t.len()
            }
        }
    }

    fn rebuild_from(&mut self, state: &ShaleUiState) {
        let rows = match state.active_tree.as_ref() {
            None => {
                self.conversation_id = None;
                self.active_leaf = None;
                self.tree_len = 0;
                Vec::new()
            }
            Some(tree) => {
                self.conversation_id = Some(tree.conversation().id);
                self.active_leaf = tree.conversation().active_leaf;
                self.tree_len = tree.len();

                tree.branch_map_rows()
            }
        };

        self.valid = true;
        self.generation = state.branch_map_generation;
        self.active_leaf_row = rows.iter().position(|row| row.is_active_leaf);
        // Every sibling after the first is one fork, wherever it sits in the tree.
        self.fork_count = rows.iter().filter(|row| row.sibling_index > 0).count();
        self.rows = Arc::new(rows);
        self.rebuild_count = self.rebuild_count.saturating_add(1);
    }
}

/// Active presentation mode inside the right-hand Artifact / Diff Side Pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ArtifactViewMode {
    /// Syntax-highlighted source view with clickable 1-based line gutter.
    #[default]
    Code,
    /// Unified red/green hunk diff with dual old/new line-number gutters.
    UnifiedDiff,
    /// Aligned two-column side-by-side diff view.
    SplitDiff,
    /// Native GPUI rich preview (Markdown, Mermaid vector diagram, HTML/SVG summary).
    Preview,
}

/// Interactive state for the collapsible, resizable right-hand Artifact / Diff Side Pane.
#[derive(Debug, Clone)]
pub struct ArtifactPaneState {
    pub open: bool,
    pub width_px: f32,
    pub selected_artifact_id: Option<String>,
    /// Single-revision fallback when opening an ad-hoc short code block directly via `Open in Pane`.
    pub ad_hoc_artifact: Option<ArtifactHistory>,
    /// 0-based revision index within the active [`ArtifactHistory`].
    pub selected_version_idx: usize,
    pub view_mode: ArtifactViewMode,
    pub dropdown_open: bool,
    pub active_hunk_idx: usize,
    /// Optional 1-based line selection range for `Ask about selection`.
    pub selection_start_line: Option<usize>,
    pub selection_end_line: Option<usize>,
    /// Whether the right Inspector was auto-collapsed when opening the pane on `< 1280px` viewports.
    pub restore_inspector_on_close: bool,
    /// Active drag resize anchor `(start_mouse_x, start_width_px)` when dragging the left border handle.
    pub resizing_anchor: Option<(f32, f32)>,
}

impl Default for ArtifactPaneState {
    fn default() -> Self {
        Self {
            open: false,
            width_px: ARTIFACT_PANE_DEFAULT_WIDTH,
            selected_artifact_id: None,
            ad_hoc_artifact: None,
            selected_version_idx: 0,
            view_mode: ArtifactViewMode::Code,
            dropdown_open: false,
            active_hunk_idx: 0,
            selection_start_line: None,
            selection_end_line: None,
            restore_inspector_on_close: false,
            resizing_anchor: None,
        }
    }
}

impl ArtifactPaneState {
    /// Selects a 1-based line (or extends the range when `extend` is true).
    pub fn select_line(&mut self, line_no: usize, extend: bool) {
        let line = line_no.max(1);
        if extend {
            if let Some(start) = self.selection_start_line {
                self.selection_end_line = Some(line);
                let _ = start;
            } else {
                self.selection_start_line = Some(line);
                self.selection_end_line = Some(line);
            }
        } else if self.selection_start_line == Some(line) && self.selection_end_line == Some(line) {
            self.selection_start_line = None;
            self.selection_end_line = None;
        } else {
            self.selection_start_line = Some(line);
            self.selection_end_line = Some(line);
        }
    }

    /// Returns the normalized `(lo, hi)` 1-based inclusive line selection range, if any.
    #[must_use]
    pub fn selected_line_range(&self) -> Option<(usize, usize)> {
        let a = self.selection_start_line?;
        let b = self.selection_end_line.unwrap_or(a);
        Some((a.min(b), a.max(b)))
    }

    /// Clears the current line selection.
    pub fn clear_selection(&mut self) {
        self.selection_start_line = None;
        self.selection_end_line = None;
    }

    /// Clamps and updates the pane width in logical pixels (`360px..=680px`).
    pub fn set_width(&mut self, width: f32) {
        if width.is_finite() {
            self.width_px = width.clamp(ARTIFACT_PANE_MIN_WIDTH, ARTIFACT_PANE_MAX_WIDTH);
        }
    }

    /// Resets conversation-scoped artifact selection state while preserving user
    /// layout preferences (`open`, `width_px`, `restore_inspector_on_close`).
    pub fn reset_for_conversation_change(&mut self) {
        self.selected_artifact_id = None;
        self.ad_hoc_artifact = None;
        self.selected_version_idx = 0;
        self.view_mode = ArtifactViewMode::Code;
        self.dropdown_open = false;
        self.active_hunk_idx = 0;
        self.clear_selection();
        self.resizing_anchor = None;
    }

    /// Clamps a stored [`ArtifactViewMode`] to a mode supported by the active revision,
    /// falling back to [`ArtifactViewMode::Code`] when diff or preview is unavailable.
    #[must_use]
    pub fn effective_view_mode(
        stored: ArtifactViewMode,
        can_diff: bool,
        can_preview: bool,
    ) -> ArtifactViewMode {
        match stored {
            ArtifactViewMode::UnifiedDiff | ArtifactViewMode::SplitDiff if !can_diff => {
                ArtifactViewMode::Code
            }
            ArtifactViewMode::Preview if !can_preview => ArtifactViewMode::Code,
            other => other,
        }
    }
}

/// Names of one indexed file, folded with [`fold_for_match`] for `@` mention filtering.
#[derive(Debug, Clone)]
struct IndexedFileMatchKeys {
    relative_path: String,
    folder_name: String,
}

/// Complete presentation state for [`crate::ShaleRootView`].
#[derive(Debug, Clone)]
pub struct ShaleUiState {
    /// The user's home directory. `shale-app` sets it, because this crate must not read the
    /// environment. Save dialogs start in its Downloads folder.
    pub home_dir: Option<std::path::PathBuf>,
    pub mode: AppMode,
    pub settings_tab: SettingsTab,
    pub sidebar_collapsed: bool,
    /// Sidebar row with the keyboard focus. It may be hidden or gone: use
    /// [`Self::visible_sidebar_focus`] before acting on it.
    pub sidebar_focus: Option<SidebarFocusTarget>,
    pub inspector_collapsed: bool,
    pub inspector_user_pinned_open: bool,
    pub artifact_pane: ArtifactPaneState,
    pub inspector_system_prompt_open: bool,
    pub reduced_motion: bool,
    pub always_visible_focus_rings: bool,
    /// Interface language chosen in Settings.
    pub language: UiLocale,
    /// Language that this window was opened with.
    pub(crate) language_at_start: UiLocale,
    pub show_perf_chip: bool,
    pub command_palette_open: bool,
    pub command_palette_query: String,
    pub command_palette_selected: usize,
    pub command_palette_no_match_feedback: bool,
    pub global_search_open: bool,
    pub global_search_role_filter: Option<Role>,
    pub global_search_has_code_only: bool,
    pub global_search_selected: usize,
    pub keyboard_cheatsheet_open: bool,
    pub notification_history_open: bool,
    pub quick_ask_open: bool,
    /// Destructive action waiting for the user's answer in the confirmation dialog.
    pub pending_delete: Option<PendingDelete>,
    pub slash_menu_open: bool,
    pub slash_menu_selected: usize,
    /// `true` once the arrow keys moved the picker highlight for the current draft.
    pub slash_menu_navigated: bool,
    pub mention_menu_open: bool,
    pub mention_trigger: Option<MentionTrigger>,
    pub mention_selected: usize,
    /// Written only by the [`CoreEvent::IndexedFilesLoaded`] reducer, which keeps
    /// `indexed_file_match_keys` in step.
    pub(crate) indexed_files: Vec<IndexedFileEntry>,
    /// Folded names of `indexed_files`, index for index, computed once per load because
    /// [`Self::mention_entries`] runs on every composer render.
    indexed_file_match_keys: Vec<IndexedFileMatchKeys>,
    pub knowledge_preview_hits: Vec<KnowledgePreviewHit>,
    pub pending_url_fetches: Vec<String>,
    /// Images pasted into the current composer contents that are still being converted to PNG,
    /// by the id their attachment will have. Sending waits for them.
    pub(crate) pending_image_conversions: Vec<AttachmentId>,
    pub preview_attachment_id: Option<AttachmentId>,
    /// Attachment of a sent message whose preview is open, by position in the message.
    pub opened_message_attachment: Option<(MessageId, usize)>,
    pub in_chat_find_open: bool,
    pub in_chat_find_query: String,
    pub in_chat_find_matches: Vec<InChatFindMatch>,
    /// Maps each matching `MessageId` to its contiguous index range in `in_chat_find_matches`.
    pub in_chat_find_matches_by_message: HashMap<MessageId, Range<usize>>,
    /// Sorted, deduplicated active-branch row indices that currently contain at least one match.
    pub in_chat_find_matched_rows: Vec<usize>,
    /// Messages whose collapsible reasoning block was auto-expanded by In-Chat Find.
    pub in_chat_find_auto_expanded_reasoning: HashSet<MessageId>,
    pub in_chat_find_current: usize,
    pub sidebar_search_query: String,
    pub search_query: String,
    pub search_hits: Vec<SearchHit>,
    pub search_elapsed_ms: u64,
    /// Monotonic per-window sequence number of the latest Global Search request issued by this window.
    pub search_request_seq: u64,
    /// Highest Global Search request sequence applied to this window's search results.
    pub last_applied_search_seq: u64,
    /// Whether the engine's search index covers every message.
    pub search_index_status: SearchIndexStatus,
    /// Whether `search_hits` can lack messages because the search index was incomplete.
    /// Stays set after the index is ready until the repeated search has answered.
    pub search_results_incomplete: bool,
    /// The search in flight repeats the shown one, so its answer keeps the selected hit.
    search_is_repeat: bool,
    pub highlighted_message_id: Option<MessageId>,
    pub pending_scroll_message_id: Option<MessageId>,
    /// Whether the reload may activate another branch to show `pending_scroll_message_id`.
    ///
    /// False when the message was on the active branch as the jump started. If it is not there
    /// any more, the branch changed since (for example by a compaction) and that change stands.
    pub pending_scroll_may_switch_branch: bool,
    pub is_dark: bool,
    /// The theme on screen. While [`Self::theme_follows_system`] is on, it is one of the pair.
    pub active_theme_name: String,
    pub theme_follows_system: bool,
    pub system_light_theme: String,
    pub system_dark_theme: String,
    /// Whether the system last reported a dark appearance for this window.
    pub system_is_dark: bool,
    /// The system's setting at startup, where it was known before GPUI could tell. On Linux
    /// GPUI says light until the desktop portal answers.
    pub reported_system_is_dark: Option<bool>,
    pub custom_themes: Vec<ShaleThemeTokens>,
    pub ui_font_scale: f32,
    pub prose_size_px: f32,
    pub code_size_px: f32,
    pub line_height: f32,
    pub compact_density: bool,
    pub send_mode: SendMode,
    /// Stable per-window scope identifier used to isolate window-local commands and results.
    pub window_id: WindowId,
    /// When true (multi-window mode), ignores broadcast `ConversationLoaded` events for
    /// conversations this window did not explicitly request.
    pub multi_window_scoped: bool,
    /// When true (secondary windows), the window takes over the app-wide theme that is already
    /// applied instead of applying its own defaults, which would restyle every open window.
    pub inherit_global_theme: bool,
    /// When true on a newly launched primary window, allows the first bootstrap
    /// `ConversationLoaded` event to populate `active_tree` once. Blank secondary
    /// windows keep this `false` so they never hijack clicks from another window.
    pub accept_initial_conversation: bool,
    /// Set by the first `ConversationsLoaded` event. Until then an empty `conversations`
    /// list means "still loading", not "this profile has no conversations".
    pub conversations_loaded: bool,
    /// Tracks whether this window has already hydrated persisted preferences at least once,
    /// so subsequent `PreferencesLoaded` broadcasts do not clobber window-local pane collapse state.
    pub preferences_hydrated: bool,
    /// Changes made here that win over `PreferencesLoaded` until one of them carries the
    /// new value. Another window's save would otherwise undo text still being typed.
    pub unconfirmed_preferences: Vec<UnconfirmedPreference>,
    /// The stored preferences as last received, without this window's unconfirmed changes.
    pub last_loaded_preferences: Option<Box<AppPreferences>>,
    /// The defaults and the preferences after each change made before this window was
    /// hydrated. All are sent again with the next change, because the engine may have refused
    /// them. Empty while nothing was changed, and after hydration.
    pub preference_states_before_hydration: Vec<AppPreferences>,
    /// The budget the user asked to save, until the engine reports whether it was saved.
    pub budget_awaiting_confirmation: Option<f64>,
    /// Chat settings that new windows start with, as last loaded or saved.
    default_chat_settings: Option<ChatSettings>,
    /// This window's chat settings when they were last loaded or saved. While they are
    /// unchanged, saving some other preference leaves the shared default alone.
    saved_chat_settings: Option<ChatSettings>,
    /// Set when the app decides which window shows a toast of the engine. This window then
    /// shows only the [`CoreEvent::Notification`]s it is given, and no toast for other events.
    pub notices_shown_by_app: bool,
    /// Preferences as last loaded from or sent to the engine. Saving sends only
    /// what differs from them.
    pub preferences_base: AppPreferences,
    /// Conversation this window selected and is still waiting to load.
    pub pending_conversation_id: Option<ConversationId>,
    /// Set while [`Self::pending_conversation_id`] is the chat of the last launch, which the user
    /// did not pick. Text typed before it has loaded belongs to it.
    pub initial_conversation_id: Option<ConversationId>,
    /// Open conversation that missed engine events and was not reloaded, because the lag
    /// resync asked for [`Self::pending_conversation_id`] instead.
    pub unrefreshed_conversation_id: Option<ConversationId>,
    /// Correlation token of the create this window will switch to once it succeeds. Cleared when
    /// the user opens another chat first; sends in [`Self::pending_sends`] still go out, but
    /// without switching the window.
    pub pending_create_request_id: Option<u64>,
    pub auto_title_conversations: bool,
    pub auto_title_mode: AutoTitleMode,
    pub show_timestamps: bool,
    /// Optional explicit timezone offset for message header timestamps.
    ///
    /// When `None` (default), message headers format timestamps in the system's
    /// local timezone (`chrono::Local`). Setting a fixed offset enables deterministic
    /// timezone rendering in tests and previews.
    pub timestamp_offset: Option<FixedOffset>,
    pub update_check_status: Option<String>,
    pub update_check_result: Option<UpdateCheckStatus>,
    pub global_quick_ask_shortcut: String,
    /// Carried through saves unchanged; see [`AppPreferences::keep_in_tray`].
    pub keep_in_tray: bool,
    /// Whether the next launch opens the chat that was used last.
    pub restore_last_conversation: bool,
    pub global_hotkey_status: GlobalHotkeyStatus,
    pub recording_global_shortcut: bool,
    pub global_shortcut_conflict: Option<String>,
    pub conversations: Vec<ConversationSummary>,
    pub folders: Vec<Folder>,
    pub folder_ui: FolderUiState,
    pub collapsed_folders: HashSet<FolderId>,
    pub creating_folder: bool,
    pub renaming_folder_id: Option<FolderId>,
    pub active_thread_menu_id: Option<ConversationId>,
    /// Message whose permanent deletion (with every reply below it) awaits confirmation.
    pub pending_delete_message_id: Option<MessageId>,
    /// Deletions confirmed in any window that the engine has not answered yet. Edits and
    /// "Continue" wait for them, because the message these commands name may be about to
    /// disappear.
    pub deleting_messages: HashSet<(ConversationId, MessageId)>,
    pub renaming_conversation_id: Option<ConversationId>,
    pub active_tree: Option<ConversationTree>,
    pub active_provider_id: Option<ProviderId>,
    /// See [`AppPreferences::active_provider_id_is_exact`].
    pub active_provider_id_is_exact: bool,
    /// See [`AppPreferences::active_model_was_picked`].
    pub active_model_was_picked: bool,
    /// What `active_provider_id` was before `repair_active_provider_id` filled it in. `None`
    /// while it comes from the user, a preset or the stored preferences.
    pub(crate) provider_id_before_repair: Option<Option<ProviderId>>,
    /// Whether `adopt_local_promise_of_default` marked the default as local only. Another preset
    /// from a different window then takes that back, because its preferences came without a mark.
    pub(crate) local_promise_was_adopted: bool,
    /// The preset with which the user has just named a provider, until
    /// `repair_active_provider_id` can use that answer.
    pub(crate) preset_with_open_answer: Option<PresetId>,
    /// The provider named in an edit of the active preset that the engine has not saved yet.
    pub(crate) unsaved_answer: Option<(PresetId, PresetInstance)>,
    /// Presets sent from the preset editor of this window that the engine has not saved yet.
    pub(crate) submitted_presets: Vec<AssistantPreset>,
    /// Stored data that the engine could not read, with the reason.
    pub(crate) unreadable_data: Vec<(StoredData, String)>,
    /// Address of the scanned server behind a selection without a card, see
    /// [`AppPreferences::active_scanned_url`].
    pub active_scanned_url: Option<String>,
    pub active_provider: ProviderKind,
    pub active_model_id: String,
    /// Whether Shale chose the default for new chats, see [`crate::fallback`].
    pub(crate) default_stand_in: StandIn,
    /// Whether a scan for local servers has reported at least once.
    pub(crate) local_runtimes_probed: bool,
    pub model_params: ModelParams,
    /// Whether the user picked the active model for this chat, see
    /// [`shale_core::ModelBinding::chosen_by_user`].
    pub(crate) active_model_chosen: bool,
    /// Where the active card pointed when its model was chosen for this chat.
    pub(crate) active_endpoint: Option<EndpointClass>,
    /// Workspace default parked while `active_*` holds the open conversation's selection.
    pub(crate) workspace_selection: Option<ChatSelection>,
    /// `true` while the active selection is the conversation's own, unchanged by the user.
    pub(crate) selection_follows_conversation: bool,
    /// The user typed in the system prompt of the open chat, and it is not saved yet.
    pub(crate) system_prompt_edited: bool,
    /// Selection this window saved on the open chat, until the engine confirms it.
    pub(crate) unconfirmed_selection: Option<(ConversationId, ChatSelection)>,
    pub models: Vec<ModelInfo>,
    pub models_by_provider_id: HashMap<ProviderId, Vec<ModelInfo>>,
    /// Image support that providers reported in an earlier session, used until their model list
    /// is loaded again.
    pub saved_model_vision: HashMap<ProviderId, ModelVisionSupport>,
    /// Models whose server refused tools. They may be in no loaded list.
    pub tool_refusals: Vec<ToolRefusal>,
    pub providers: Vec<ProviderConfig>,
    /// Whether `providers` holds the stored cards rather than the built-in defaults.
    pub providers_loaded: bool,
    /// Last Arena request of this window, until the engine accepts it or asks about it.
    pub(crate) submitted_arena_command: Option<AppCommand>,
    pub(crate) pending_arena_leave: Option<PendingArenaLeave>,
    pub configured_keys: Vec<ProviderKind>,
    pub configured_provider_ids: Vec<ProviderId>,
    /// Providers whose key is held in memory only.
    pub session_only_provider_ids: Vec<ProviderId>,
    /// See [`CoreEvent::ProviderKeysUnreadable`].
    pub(crate) unreadable_key_provider_ids: Vec<ProviderId>,
    pub discovered_runtimes: Vec<DiscoveredRuntimeSummary>,
    pub local_discovery_in_progress: bool,
    /// Model management on the Ollama and LM Studio cards in Settings.
    pub local_models: HashMap<ProviderId, LocalModelsPanel>,
    pub last_import_summary: Option<ImportSummary>,
    /// What the next HTML export includes.
    pub html_export_options: HtmlExportOptions,
    /// The latest HTML export or redaction count of any conversation.
    pub last_html_export: Option<HtmlExportReport>,
    /// Multi-device sync setup and progress; the default means sync is off.
    pub sync_status: SyncStatus,
    pub last_external_config_import: Option<(String, usize, usize)>,
    /// A database restore waits for the next start.
    pub database_restore_prepared: bool,
    /// Backup that the user chose and has not confirmed yet.
    pub database_restore_candidate: Option<String>,
    pub presets: Vec<AssistantPreset>,
    /// `false` until the engine has sent the stored presets. `presets` holds the
    /// built-in ones before that.
    pub presets_loaded: bool,
    pub active_preset_id: Option<PresetId>,
    pub prompt_library: PromptLibrary,
    pub mcp_servers: Vec<(McpServerConfig, McpServerStatus)>,
    /// MCP requests for user input that wait for an answer, oldest first.
    pub elicitations: Vec<shale_core::ElicitationRequest>,
    pub mcp_tools: Vec<McpToolSpec>,
    pub mcp_catalog: McpCatalog,
    pub pending_mcp_requests: Vec<PendingMcpRequest>,
    /// OAuth sign-in state of remote MCP servers.
    pub mcp_auth: Vec<McpServerAuth>,
    /// Servers that the engine paused for the MCP button in the composer, as it last
    /// reported them. Use [`Self::composer_mcp_status`] to read the button's state.
    pub mcp_paused_servers: Vec<String>,
    /// Tools shown as always allowed. For display only: this copy can be out of
    /// date, so the engine alone decides whether a call may run without asking.
    pub always_allow_tools: HashSet<String>,
    /// Tools that ask again although their grant could not be removed from disk.
    pub unsaved_always_allow_revocations: HashSet<String>,
    /// MCP servers whose tool permissions are unfolded in Settings.
    pub expanded_mcp_permissions: HashSet<String>,
    /// Scoped key of the tool whose definition is unfolded in that list.
    pub expanded_mcp_definition: Option<String>,
    pub expanded_reasoning: HashSet<MessageId>,
    pub expanded_tool_outputs: HashSet<ToolCallId>,
    /// Tool calls whose argument preview the user expanded past the safety cut.
    pub expanded_tool_args: HashSet<ToolCallId>,
    pub expanded_sources: HashSet<MessageId>,
    pub knowledge_rag_enabled: bool,
    pub knowledge_embeddings: shale_core::KnowledgeEmbeddingConfig,
    pub web_search: shale_core::WebSearchConfig,
    /// Search backends with a stored API key.
    pub web_search_keys: Vec<shale_core::WebSearchBackend>,
    /// The backends of `web_search_keys` whose key is held in memory only.
    pub session_only_web_search_keys: Vec<shale_core::WebSearchBackend>,
    pub voice: VoiceConfig,
    pub dictation: Option<DictationSession>,
    pub read_aloud: Option<ReadAloudSession>,
    /// Audio models last listed for each capability, kept out of [`Self::models`].
    pub audio_models: HashMap<AudioCapability, Vec<String>>,
    pub knowledge_folders: Vec<KnowledgeFolder>,
    /// Dropped folders waiting for the user to confirm them, oldest first.
    pub pending_folder_proposals: Vec<shale_core::KnowledgeFolderProposal>,
    /// Queued and running folder indexes by folder id.
    pub knowledge_index_progress: HashMap<String, KnowledgeIndexProgress>,
    /// Knowledge folder ids whose list of skipped files is open in Settings.
    pub expanded_knowledge_reports: HashSet<String>,
    /// Per-conversation folder choices by folder ID. Folders without an entry
    /// follow [`KnowledgeFolder::enabled`].
    pub conversation_knowledge_overrides: HashMap<ConversationId, HashMap<String, bool>>,
    /// Folder choices for a new chat that has no persisted conversation yet.
    pub draft_knowledge_overrides: HashMap<String, bool>,
    pub message_citations: HashMap<MessageId, Vec<KnowledgeCitation>>,
    /// Owning conversation for each cached citation entry so `ConversationDeleted` can prune
    /// inactive conversations' citations without loading their message trees.
    message_citation_conversations: HashMap<MessageId, ConversationId>,
    /// Insertion/recency order (oldest at front, most recent at back) for bounded citation eviction.
    message_citation_order: VecDeque<MessageId>,
    /// Finished replies that storage has not accepted yet, so they exist only in memory.
    pub unsaved_reply_ids: HashSet<MessageId>,
    pub copied_message_id: Option<MessageId>,
    pub copied_plain_message_id: Option<MessageId>,
    pub editing_message_id: Option<MessageId>,
    pub composer_attachments: Vec<Attachment>,
    /// Names of the attachments that the notification on screen says were refused.
    refused_attachments: Vec<String>,
    /// Draft replaced by [`Self::begin_message_edit`], restored by [`Self::end_message_edit`].
    stashed_composer_draft: Option<ComposerDraft>,
    /// Model the restored draft in the composer was written for. It applies to that one message
    /// and never changes the window's own model. Read it through [`Self::composer_model`].
    pub(crate) composer_draft_model: Option<ModelSelection>,
    pub arena_session: Option<ArenaSession>,
    /// Provider and model per comparison column. Request parameters are resolved separately by
    /// [`Self::resolved_arena_targets`], so `params` here may be out of date.
    pub arena_slots: Vec<ArenaTarget>,
    /// Per-column parameter overrides, indexed like `arena_slots`. A missing or `None` entry
    /// inherits the active chat preset and parameters.
    arena_param_overrides: Vec<Option<ModelParams>>,
    /// Whether [`Self::arena_param_overrides`] come from a past run that continued a chat.
    arena_overrides_are_from_a_chat: bool,
    /// Column whose parameter editor is open.
    pub arena_param_editor: Option<usize>,
    pub arena_history: ArenaHistoryState,
    pub arena_slots_customized: bool,
    /// Branch the next run continues, or `None` to send the prompt on its own.
    pub arena_branch_point: Option<ArenaBranchPoint>,
    pub arena_sync_scroll: bool,
    pub arena_diff_mode: bool,
    pub model_picker_target: Option<ModelPickerTarget>,
    pub model_picker_query: String,
    pub model_picker_selected: usize,
    pub quick_ask: QuickAskState,
    pub cost_summary: CostSummary,
    pub cost_summaries: HashMap<CostPeriod, CostSummary>,
    pub monthly_cost_summary: CostSummary,
    pub cost_period: CostPeriod,
    /// Spend over time per period, made once per update so that drawing it is cheap.
    pub usage_charts: HashMap<CostPeriod, Arc<UsageChart>>,
    /// Periods whose latest request failed.
    pub usage_failures: HashSet<CostPeriod>,
    /// Period this window asked for and has no answer to yet.
    awaited_usage_period: Option<CostPeriod>,
    /// Whether the chart's figures are also listed as text.
    pub usage_table_open: bool,
    /// Providers whose model rows are hidden in the Usage & Cost table.
    pub collapsed_usage_providers: HashSet<ProviderKind>,
    /// Ratings per model for each period the engine has reported.
    pub rating_summaries: HashMap<CostPeriod, Vec<ModelRatings>>,
    pub rating_note_editor: Option<RatingNoteEditor>,
    pub monthly_budget_usd: f64,
    pub budget_warning_pct: f64,
    /// Seconds a chat request may wait for response headers before it fails.
    pub response_header_timeout_secs: u32,
    /// Context size and residency choices for each Ollama provider card.
    pub ollama: BTreeMap<ProviderId, OllamaSettings>,
    pub confirm_over_budget_send: bool,
    /// Prices the user has set, see [`AppPreferences::provider_prices`].
    pub provider_prices: Vec<ProviderPrice>,
    pub context_budget_popover_open: bool,
    pub pending_over_budget_confirm: bool,
    /// Price of the picture that the held draft asks for, or 0.
    pub(crate) held_draft_cost_usd: f64,
    /// A send was held because the active model is known not to accept the staged images.
    pub pending_text_only_images_confirm: bool,
    pub pending_arena_over_budget_confirm: bool,
    /// Regenerate, Continue, compaction, or retitle command awaiting over-budget confirmation.
    pub pending_paid_command: Option<PendingPaidCommand>,
    /// Column whose retry the over-budget confirmation is about, or `None` for a whole run.
    pub pending_arena_retry_column: Option<usize>,
    pub compaction_in_progress: bool,
    pub compacting_conversation_id: Option<ConversationId>,
    pub perf: PerfMetrics,
    pub token_rate_samples: Vec<f32>,
    pub notifications: Vec<ToastMessage>,
    /// How long new toasts stay visible.
    pub notification_duration: NotificationDuration,
    /// Whether the user allows system notifications while Shale is not in front.
    pub system_notifications: bool,
    /// Replies, waiting tools and Arena results in every conversation, also those not open here.
    pub(crate) activity: ActivityTracker,
    /// Set while another window or application is in front, which also suspends toast countdowns.
    pub(crate) window_inactive: bool,
    /// Recent notifications, oldest first, capped at [`crate::status::MAX_NOTIFICATION_LOG_ENTRIES`].
    pub notification_log: VecDeque<NotificationLogEntry>,
    /// Texts for the polite screen reader live region.
    pub polite_announcements: AnnouncementQueue,
    /// Texts for the assertive screen reader live region.
    pub assertive_announcements: AnnouncementQueue,
    /// Replies in any conversation whose start was announced and that have not ended yet.
    pub(crate) announced_reply_ids: HashSet<MessageId>,
    /// Whether a screen reader was running when the last frame was drawn.
    pub(crate) screen_reader_was_active: bool,
    /// Set while applying an event that every window receives, if another window announces the
    /// toast it shows.
    pub toasts_announced_elsewhere: bool,
    pub standalone_quick_ask: bool,
    pub local_ollama_detected: bool,
    pub secret_store_volatile: bool,
    /// First messages whose conversation is being created, matched by `request_id`. The engine
    /// has them already. They are kept to give the text back if the create fails.
    pub pending_sends: Vec<PendingSend>,
    /// First messages whose create failed, kept until the user restores or discards them.
    pub failed_sends: Vec<PendingSend>,
    next_toast_id: u64,
    /// Where [`Self::sidebar_focus`] was last seen among the focusable rows, so the arrow keys
    /// continue from there after its row disappears.
    sidebar_focus_position: usize,
    sidebar_generation: u64,
    branch_map_generation: u64,
    context_gauge: ContextGauge,
    active_path_cache: RefCell<ActivePathCache>,
    arena_text_cache: RefCell<ArenaTextCache>,
    message_text_cache: RefCell<MessageTextCache>,
    /// Same as `message_text_cache`, for the reasoning text of messages.
    reasoning_text_cache: RefCell<MessageTextCache>,
    sidebar_cache: RefCell<SidebarCache>,
    branch_map_cache: RefCell<BranchMapCache>,
    pub(crate) model_picker_cache: RefCell<ModelPickerCache>,
}

impl Default for ShaleUiState {
    fn default() -> Self {
        let presets = builtin_presets();
        let active_preset_id = presets.first().map(|p| p.id);
        let mut state = Self {
            home_dir: None,
            mode: AppMode::Chat,
            settings_tab: SettingsTab::Providers,
            sidebar_collapsed: false,
            sidebar_focus: None,
            inspector_collapsed: true,
            inspector_user_pinned_open: false,
            artifact_pane: ArtifactPaneState::default(),
            inspector_system_prompt_open: false,
            reduced_motion: false,
            always_visible_focus_rings: false,
            language: UiLocale::En,
            language_at_start: UiLocale::En,
            show_perf_chip: false,
            command_palette_open: false,
            command_palette_query: String::new(),
            command_palette_selected: 0,
            command_palette_no_match_feedback: false,
            global_search_open: false,
            global_search_role_filter: None,
            global_search_has_code_only: false,
            global_search_selected: 0,
            keyboard_cheatsheet_open: false,
            notification_history_open: false,
            quick_ask_open: false,
            pending_delete: None,
            slash_menu_open: false,
            slash_menu_selected: 0,
            slash_menu_navigated: false,
            mention_menu_open: false,
            mention_trigger: None,
            mention_selected: 0,
            indexed_files: Vec::new(),
            indexed_file_match_keys: Vec::new(),
            knowledge_preview_hits: Vec::new(),
            pending_url_fetches: Vec::new(),
            pending_image_conversions: Vec::new(),
            preview_attachment_id: None,
            opened_message_attachment: None,
            in_chat_find_open: false,
            in_chat_find_query: String::new(),
            in_chat_find_matches: Vec::new(),
            in_chat_find_matches_by_message: HashMap::new(),
            in_chat_find_matched_rows: Vec::new(),
            in_chat_find_auto_expanded_reasoning: HashSet::new(),
            in_chat_find_current: 0,
            sidebar_search_query: String::new(),
            search_query: String::new(),
            search_hits: Vec::new(),
            search_elapsed_ms: 0,
            search_request_seq: 0,
            last_applied_search_seq: 0,
            search_index_status: SearchIndexStatus::Ready,
            search_results_incomplete: false,
            search_is_repeat: false,
            highlighted_message_id: None,
            pending_scroll_message_id: None,
            pending_scroll_may_switch_branch: false,
            is_dark: true,
            active_theme_name: "Shale Dark".into(),
            theme_follows_system: false,
            system_light_theme: DEFAULT_SYSTEM_LIGHT_THEME.into(),
            system_dark_theme: DEFAULT_SYSTEM_DARK_THEME.into(),
            system_is_dark: true,
            reported_system_is_dark: None,
            custom_themes: Vec::new(),
            ui_font_scale: 1.0,
            prose_size_px: 14.0,
            code_size_px: 13.0,
            line_height: 1.55,
            compact_density: false,
            send_mode: SendMode::EnterSends,
            window_id: WindowId::new(),
            multi_window_scoped: false,
            inherit_global_theme: false,
            accept_initial_conversation: false,
            conversations_loaded: false,
            preferences_hydrated: false,
            preference_states_before_hydration: Vec::new(),
            budget_awaiting_confirmation: None,
            unconfirmed_preferences: Vec::new(),
            last_loaded_preferences: None,
            default_chat_settings: None,
            saved_chat_settings: None,
            notices_shown_by_app: false,
            preferences_base: AppPreferences::default(),
            pending_conversation_id: None,
            initial_conversation_id: None,
            unrefreshed_conversation_id: None,
            pending_create_request_id: None,
            auto_title_conversations: true,
            auto_title_mode: AutoTitleMode::ActiveModel,
            show_timestamps: true,
            timestamp_offset: None,
            update_check_status: None,
            update_check_result: None,
            global_quick_ask_shortcut: DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.into(),
            keep_in_tray: false,
            restore_last_conversation: true,
            global_hotkey_status: GlobalHotkeyStatus::default(),
            recording_global_shortcut: false,
            global_shortcut_conflict: None,
            conversations: Vec::new(),
            folders: Vec::new(),
            collapsed_folders: HashSet::new(),
            creating_folder: false,
            renaming_folder_id: None,
            folder_ui: FolderUiState::default(),
            active_thread_menu_id: None,
            pending_delete_message_id: None,
            deleting_messages: HashSet::new(),
            renaming_conversation_id: None,
            active_tree: None,
            active_provider_id: None,
            active_provider_id_is_exact: false,
            active_model_was_picked: false,
            provider_id_before_repair: None,
            local_promise_was_adopted: false,
            preset_with_open_answer: None,
            unsaved_answer: None,
            submitted_presets: Vec::new(),
            unreadable_data: Vec::new(),
            active_scanned_url: None,
            active_provider: ProviderKind::Anthropic,
            active_model_id: DEFAULT_MODEL_ID.into(),
            model_params: ModelParams::default(),
            workspace_selection: None,
            active_model_chosen: false,
            active_endpoint: None,
            selection_follows_conversation: false,
            default_stand_in: StandIn::No,
            local_runtimes_probed: false,
            system_prompt_edited: false,
            unconfirmed_selection: None,
            models: builtin_model_catalog(),
            models_by_provider_id: HashMap::new(),
            saved_model_vision: HashMap::new(),
            tool_refusals: Vec::new(),
            providers: ProviderConfig::default_configs(),
            providers_loaded: false,
            submitted_arena_command: None,
            pending_arena_leave: None,
            configured_keys: Vec::new(),
            unreadable_key_provider_ids: Vec::new(),
            configured_provider_ids: Vec::new(),
            session_only_provider_ids: Vec::new(),
            discovered_runtimes: Vec::new(),
            local_discovery_in_progress: false,
            local_models: HashMap::new(),
            last_import_summary: None,
            html_export_options: HtmlExportOptions::default(),
            last_html_export: None,
            sync_status: SyncStatus::default(),
            last_external_config_import: None,
            database_restore_prepared: false,
            database_restore_candidate: None,
            presets,
            presets_loaded: false,
            active_preset_id,
            prompt_library: PromptLibrary::with_defaults(),
            mcp_servers: Vec::new(),
            elicitations: Vec::new(),
            mcp_tools: Vec::new(),
            mcp_catalog: McpCatalog::default(),
            pending_mcp_requests: Vec::new(),
            mcp_auth: Vec::new(),
            mcp_paused_servers: Vec::new(),
            always_allow_tools: HashSet::new(),
            unsaved_always_allow_revocations: HashSet::new(),
            expanded_mcp_permissions: HashSet::new(),
            expanded_mcp_definition: None,
            expanded_reasoning: HashSet::new(),
            expanded_tool_outputs: HashSet::new(),
            expanded_tool_args: HashSet::new(),
            expanded_sources: HashSet::new(),
            knowledge_rag_enabled: true,
            knowledge_embeddings: shale_core::KnowledgeEmbeddingConfig::default(),
            web_search: shale_core::WebSearchConfig::default(),
            web_search_keys: Vec::new(),
            session_only_web_search_keys: Vec::new(),
            voice: VoiceConfig::default(),
            dictation: None,
            read_aloud: None,
            audio_models: HashMap::new(),
            knowledge_folders: Vec::new(),
            pending_folder_proposals: Vec::new(),
            knowledge_index_progress: HashMap::new(),
            expanded_knowledge_reports: HashSet::new(),
            conversation_knowledge_overrides: HashMap::new(),
            draft_knowledge_overrides: HashMap::new(),
            message_citations: HashMap::new(),
            message_citation_conversations: HashMap::new(),
            message_citation_order: VecDeque::new(),
            unsaved_reply_ids: HashSet::new(),
            copied_message_id: None,
            copied_plain_message_id: None,
            editing_message_id: None,
            composer_attachments: Vec::new(),
            refused_attachments: Vec::new(),
            stashed_composer_draft: None,
            composer_draft_model: None,
            arena_session: None,
            arena_slots: Vec::new(),
            arena_param_overrides: Vec::new(),
            arena_overrides_are_from_a_chat: false,
            arena_param_editor: None,
            arena_history: ArenaHistoryState::default(),
            arena_slots_customized: false,
            arena_branch_point: None,
            arena_sync_scroll: true,
            arena_diff_mode: false,
            model_picker_target: None,
            model_picker_query: String::new(),
            model_picker_selected: 0,
            quick_ask: QuickAskState::default(),
            cost_summary: CostSummary::default(),
            cost_summaries: HashMap::new(),
            monthly_cost_summary: CostSummary::default(),
            cost_period: CostPeriod::Last30Days,
            usage_charts: HashMap::new(),
            usage_failures: HashSet::new(),
            awaited_usage_period: None,
            usage_table_open: false,
            collapsed_usage_providers: HashSet::new(),
            rating_summaries: HashMap::new(),
            rating_note_editor: None,
            monthly_budget_usd: 25.0,
            budget_warning_pct: 80.0,
            response_header_timeout_secs: shale_core::DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS,
            ollama: BTreeMap::new(),
            confirm_over_budget_send: false,
            provider_prices: Vec::new(),
            context_budget_popover_open: false,
            pending_over_budget_confirm: false,
            held_draft_cost_usd: 0.0,
            pending_text_only_images_confirm: false,
            pending_arena_over_budget_confirm: false,
            pending_paid_command: None,
            pending_arena_retry_column: None,
            compaction_in_progress: false,
            compacting_conversation_id: None,
            perf: PerfMetrics::default(),
            token_rate_samples: Vec::new(),
            notifications: Vec::new(),
            notification_duration: NotificationDuration::default(),
            system_notifications: false,
            activity: ActivityTracker::default(),
            window_inactive: false,
            notification_log: VecDeque::new(),
            polite_announcements: AnnouncementQueue::default(),
            assertive_announcements: AnnouncementQueue::default(),
            announced_reply_ids: HashSet::new(),
            screen_reader_was_active: false,
            toasts_announced_elsewhere: false,
            standalone_quick_ask: false,
            local_ollama_detected: false,
            secret_store_volatile: false,
            pending_sends: Vec::new(),
            failed_sends: Vec::new(),
            next_toast_id: 1,
            sidebar_focus_position: 0,
            sidebar_generation: 1,
            branch_map_generation: 1,
            context_gauge: ContextGauge::default(),
            active_path_cache: RefCell::new(ActivePathCache::default()),
            arena_text_cache: RefCell::new(ArenaTextCache::default()),
            message_text_cache: RefCell::new(MessageTextCache::default()),
            reasoning_text_cache: RefCell::new(MessageTextCache::default()),
            sidebar_cache: RefCell::new(SidebarCache::default()),
            branch_map_cache: RefCell::new(BranchMapCache::default()),
            model_picker_cache: RefCell::new(ModelPickerCache::default()),
        };
        state.sync_default_arena_slots();
        state.preferences_base = state.to_preferences();
        state
    }
}

impl ShaleUiState {
    /// Clears cached `Arc<str>` snapshots for thread message bodies and reasoning.
    pub fn invalidate_message_text_cache(&mut self) {
        self.message_text_cache.get_mut().clear();
        self.reasoning_text_cache.get_mut().clear();
    }

    fn mark_message_text_dirty(&mut self, msg_id: MessageId) {
        self.message_text_cache.get_mut().mark_dirty(msg_id);
    }

    /// Returns a cached `Arc<str>` snapshot for message `msg_id` on the active conversation
    /// (O(1) clone with stable pointer across frames while unchanged).
    #[must_use]
    pub fn message_content_shared(&self, msg_id: MessageId, content: &str) -> Arc<str> {
        let conv_id = self.active_tree.as_ref().map(|t| t.conversation().id);
        self.message_text_cache
            .borrow_mut()
            .get_or_insert(conv_id, msg_id, content)
    }

    /// Returns the word and token counts of message `msg_id` on the active conversation,
    /// scanning `content` only when it changed since the last call.
    #[must_use]
    pub(crate) fn message_text_counts(
        &self,
        msg_id: MessageId,
        content: &str,
    ) -> MessageTextCounts {
        let conv_id = self.active_tree.as_ref().map(|t| t.conversation().id);
        self.message_text_cache
            .borrow_mut()
            .counts(conv_id, msg_id, content)
    }

    /// Returns the artifacts in `message` on the active conversation, extracting them only when
    /// its content changed since the last call.
    #[must_use]
    pub(crate) fn message_artifacts_shared(&self, message: &Message) -> Arc<[ArtifactRevision]> {
        let conv_id = self.active_tree.as_ref().map(|t| t.conversation().id);
        self.message_text_cache
            .borrow_mut()
            .artifacts(conv_id, message)
    }

    /// Returns a cached `Arc<str>` snapshot of the reasoning text of message `msg_id` on the
    /// active conversation, like [`Self::message_content_shared`] does for the body.
    #[must_use]
    pub(crate) fn message_reasoning_shared(&self, msg_id: MessageId, reasoning: &str) -> Arc<str> {
        let conv_id = self.active_tree.as_ref().map(|t| t.conversation().id);
        self.reasoning_text_cache
            .borrow_mut()
            .get_or_insert(conv_id, msg_id, reasoning)
    }

    /// How often visible messages were worked through, for tests of repeated renders:
    /// `[body copies, count scans, artifact scans, reasoning copies]`.
    #[cfg(test)]
    pub(crate) fn message_text_work(&self) -> [u64; 4] {
        let body = self.message_text_cache.borrow();
        [
            body.allocations,
            body.count_scans,
            body.artifact_scans,
            self.reasoning_text_cache.borrow().allocations,
        ]
    }

    /// Number of times the token counts of the next request were worked out.
    #[cfg(test)]
    pub(crate) fn next_turn_computations(&self) -> u64 {
        self.context_gauge.computations()
    }

    /// Number of times a thread message body `Arc<str>` snapshot was allocated (diagnostic/test metric).
    #[must_use]
    pub fn message_content_cache_allocations(&self) -> u64 {
        self.message_text_cache.borrow().allocations
    }

    /// Clears cached `Arc<str>` snapshots for the active Arena session.
    pub fn invalidate_arena_text_cache(&mut self) {
        self.arena_text_cache.get_mut().clear();
    }

    fn mark_arena_column_content_dirty(&mut self, column_index: usize) {
        if let Some(entry) = self
            .arena_text_cache
            .get_mut()
            .columns
            .get_mut(column_index)
        {
            entry.content_dirty = true;
        }
    }

    fn mark_arena_column_model_dirty(&mut self, column_index: usize) {
        if let Some(entry) = self
            .arena_text_cache
            .get_mut()
            .columns
            .get_mut(column_index)
        {
            entry.model_dirty = true;
        }
    }

    /// Returns a cached `Arc<str>` for the active Arena session prompt (O(1) clone after first read).
    #[must_use]
    pub fn arena_prompt_shared(&self) -> Option<Arc<str>> {
        let sess = self.arena_session.as_ref()?;
        let mut cache = self.arena_text_cache.borrow_mut();
        cache.sync_session_header(sess);
        if cache.prompt_dirty || cache.prompt_len != sess.prompt.len() {
            cache.prompt = Arc::from(sess.prompt.as_str());
            cache.prompt_len = sess.prompt.len();
            cache.prompt_dirty = false;
            cache.prompt_allocations = cache.prompt_allocations.saturating_add(1);
        }
        Some(Arc::clone(&cache.prompt))
    }

    /// Returns a cached `Arc<str>` for Arena column `idx`'s response text (O(1) clone while unchanged).
    #[must_use]
    pub fn arena_column_content_shared(&self, idx: usize) -> Option<Arc<str>> {
        let sess = self.arena_session.as_ref()?;
        let col = sess.columns.get(idx)?;
        let mut cache = self.arena_text_cache.borrow_mut();
        cache.sync_session_header(sess);
        let needs_alloc = cache
            .columns
            .get(idx)
            .is_some_and(|e| e.content_dirty || e.content_len != col.content.len());
        if needs_alloc {
            if let Some(entry) = cache.columns.get_mut(idx) {
                entry.content = Arc::from(col.content.as_str());
                entry.content_len = col.content.len();
                entry.content_dirty = false;
            }
            cache.content_allocations = cache.content_allocations.saturating_add(1);
        }
        cache.columns.get(idx).map(|e| Arc::clone(&e.content))
    }

    /// Returns a cached `Arc<str>` for Arena column `idx`'s model identifier (O(1) clone while unchanged).
    #[must_use]
    pub fn arena_column_model_id_shared(&self, idx: usize) -> Option<Arc<str>> {
        let sess = self.arena_session.as_ref()?;
        let col = sess.columns.get(idx)?;
        let mut cache = self.arena_text_cache.borrow_mut();
        cache.sync_session_header(sess);
        let entry = cache.columns.get_mut(idx)?;
        if entry.model_dirty
            || entry.model_len != col.model_id.len()
            || entry.model_id.as_ref() != col.model_id.as_str()
        {
            entry.model_id = Arc::from(col.model_id.as_str());
            entry.model_len = col.model_id.len();
            entry.model_dirty = false;
        }
        Some(Arc::clone(&entry.model_id))
    }

    /// Number of times an Arena column content `Arc<str>` snapshot was allocated (diagnostic/test metric).
    #[must_use]
    pub fn arena_content_cache_allocations(&self) -> u64 {
        self.arena_text_cache.borrow().content_allocations
    }

    /// Number of times the Arena prompt `Arc<str>` snapshot was allocated (diagnostic/test metric).
    #[must_use]
    pub fn arena_prompt_cache_allocations(&self) -> u64 {
        self.arena_text_cache.borrow().prompt_allocations
    }

    /// Marks the cached active path, sibling metadata, and branch map dirty so the next read recomputes them.
    pub fn invalidate_active_path_cache(&mut self) {
        self.active_path_cache.get_mut().valid = false;
        self.invalidate_branch_map_cache();
    }

    /// Recomputes the cached active path, per-node sibling metadata, first branched row,
    /// first pending tool call, and active-path usage/cost from the current [`Self::active_tree`],
    /// and invalidates the inspector branch-map cache.
    pub fn rebuild_active_path_cache(&mut self) {
        self.active_path_cache
            .get_mut()
            .rebuild_from(self.active_tree.as_ref());
        self.invalidate_branch_map_cache();
    }

    fn count_added_message(&mut self, conversation_id: ConversationId) {
        if let Some(summary) = self
            .conversations
            .iter_mut()
            .find(|c| c.id == conversation_id)
        {
            summary.message_count += 1;
            summary.updated_at = Utc::now();
            self.bump_sidebar_generation();
        }
    }

    /// Increments the sidebar generation counter and marks the grouped sidebar cache dirty.
    pub fn bump_sidebar_generation(&mut self) {
        self.sidebar_generation = self.sidebar_generation.saturating_add(1);
        self.sidebar_cache.get_mut().valid = false;
    }

    /// Returns the monotonic generation counter for sidebar grouping inputs.
    #[must_use]
    pub const fn sidebar_generation(&self) -> u64 {
        self.sidebar_generation
    }

    fn ensure_sidebar_cache(&self) {
        let now = Utc::now();
        match self.timestamp_offset {
            Some(offset) => self.ensure_sidebar_cache_at(&now.with_timezone(&offset)),
            None => self.ensure_sidebar_cache_at(&now.with_timezone(&Local)),
        }
    }

    fn ensure_sidebar_cache_at<Tz: TimeZone>(&self, now: &DateTime<Tz>) {
        let day = LocalDay::containing(now);
        let is_fresh = self.sidebar_cache.borrow().is_fresh_for(self, day);
        if !is_fresh {
            self.sidebar_cache.borrow_mut().rebuild_from(self, now);
        }
    }

    /// Returns when the sidebar sections change next because a new local day starts.
    pub(crate) fn next_sidebar_day_start(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        match self.timestamp_offset {
            Some(offset) => next_local_day_start(&now.with_timezone(&offset)),
            None => next_local_day_start(&now.with_timezone(&Local)),
        }
    }

    /// Returns whether the sidebar shows search results instead of the full list.
    #[must_use]
    pub fn is_sidebar_search_active(&self) -> bool {
        !self.sidebar_search_query.trim().is_empty()
    }

    /// Applies a new sidebar search text and drops the keyboard focus if its row is filtered out.
    pub fn set_sidebar_search_query(&mut self, query: String) {
        self.sidebar_search_query = query;
        self.bump_sidebar_generation();
        self.sidebar_focus = self.visible_sidebar_focus();
    }

    /// Returns the focused sidebar row, or `None` if no row is focused or it is not listed now.
    #[must_use]
    pub fn visible_sidebar_focus(&self) -> Option<SidebarFocusTarget> {
        self.sidebar_focus
            .filter(|target| self.sidebar_focus_target_position(*target).is_some())
    }

    fn sidebar_focus_target_position(&self, target: SidebarFocusTarget) -> Option<usize> {
        self.ensure_sidebar_cache();
        self.sidebar_cache
            .borrow()
            .focus_targets
            .iter()
            .position(|(candidate, _)| *candidate == target)
    }

    /// Gives the sidebar keyboard focus to `target`, if the arrow keys can reach it now.
    pub fn focus_sidebar_row(&mut self, target: SidebarFocusTarget) {
        if let Some(position) = self.sidebar_focus_target_position(target) {
            self.sidebar_focus = Some(target);
            self.sidebar_focus_position = position;
        }
    }

    /// Moves the sidebar keyboard focus to the next or previous row, wrapping at the ends.
    ///
    /// Without a focused row it starts at the open conversation. If the focused row is gone, it
    /// continues from the place where that row was.
    pub fn move_sidebar_focus(&mut self, forward: bool) {
        self.ensure_sidebar_cache();
        let len = self.sidebar_cache.borrow().focus_targets.len();
        if len == 0 {
            self.sidebar_focus = None;
            return;
        }
        let start = match self.sidebar_focus {
            Some(target) => self.sidebar_focus_target_position(target),
            None => self.active_tree.as_ref().and_then(|tree| {
                self.sidebar_focus_target_position(SidebarFocusTarget::Conversation(
                    tree.conversation().id,
                ))
            }),
        };
        let next = match (start, forward) {
            (Some(position), true) => (position + 1) % len,
            (Some(position), false) => (position + len - 1) % len,
            (None, _) => {
                // The row after a vanished one has moved up into its place.
                let gap = if self.sidebar_focus.is_some() {
                    self.sidebar_focus_position.min(len)
                } else {
                    0
                };
                if forward {
                    gap % len
                } else {
                    (gap + len - 1) % len
                }
            }
        };
        let target = self.sidebar_cache.borrow().focus_targets[next].0;
        self.focus_sidebar_row(target);
    }

    /// Opens or closes a sidebar folder. Does nothing during a search, which shows all folders
    /// open, so that the user's own choice is not changed out of sight.
    pub fn toggle_sidebar_folder(&mut self, folder_id: FolderId) {
        if self.is_sidebar_search_active() {
            return;
        }
        if !self.collapsed_folders.remove(&folder_id) {
            self.collapsed_folders.insert(folder_id);
        }
        self.bump_sidebar_generation();
    }

    /// Handles Right (`expand`) or Left on the focused sidebar row like a tree view: a folder
    /// opens or closes, an open folder leads to its first conversation, and a conversation leads
    /// back to its folder. Returns whether anything changed.
    pub fn step_sidebar_tree(&mut self, expand: bool) -> bool {
        if self.is_sidebar_search_active() {
            return false;
        }
        match self.visible_sidebar_focus() {
            Some(SidebarFocusTarget::Folder(folder_id)) => {
                let collapsed = self.collapsed_folders.contains(&folder_id);
                if collapsed == expand {
                    self.toggle_sidebar_folder(folder_id);
                    return true;
                }
                let first_child = self
                    .conversations
                    .iter()
                    .find(|c| !c.pinned && c.folder_id == Some(folder_id))
                    .map(|c| c.id);
                match first_child {
                    Some(id) if expand => {
                        self.focus_sidebar_row(SidebarFocusTarget::Conversation(id));
                        true
                    }
                    _ => false,
                }
            }
            Some(SidebarFocusTarget::Conversation(id)) if !expand => {
                let parent = self
                    .conversations
                    .iter()
                    .find(|c| c.id == id && !c.pinned)
                    .and_then(|c| c.folder_id);
                let Some(folder_id) = parent else {
                    return false;
                };
                self.focus_sidebar_row(SidebarFocusTarget::Folder(folder_id));
                true
            }
            _ => false,
        }
    }

    /// Returns the cached flattened sidebar display rows in `O(1)` time on cache hits.
    #[must_use]
    pub fn sidebar_display_rows(&self) -> Arc<Vec<SidebarDisplayRow>> {
        self.ensure_sidebar_cache();
        Arc::clone(&self.sidebar_cache.borrow().rows)
    }

    /// Whether the sidebar lists the conversation in this folder.
    pub(crate) fn is_listed_in_folder(&self, id: ConversationId, folder_id: FolderId) -> bool {
        self.ensure_sidebar_cache();
        self.sidebar_cache.borrow().folder_by_conversation.get(&id) == Some(&folder_id)
    }

    /// Returns why the sidebar lists no conversations, or `None` when it has some to show.
    ///
    /// Counts conversations rather than display rows: one inside a collapsed folder is reachable
    /// even though it has no row of its own.
    #[must_use]
    pub fn sidebar_empty_state(&self) -> Option<SidebarEmptyState> {
        if self.conversations.is_empty() {
            return self
                .conversations_loaded
                .then_some(SidebarEmptyState::NoConversations);
        }
        self.ensure_sidebar_cache();
        (self.sidebar_cache.borrow().matched_conversation_count == 0)
            .then_some(SidebarEmptyState::NoMatches)
    }

    /// Returns the index of the focused row in [`Self::sidebar_display_rows`], if it is listed.
    #[must_use]
    pub fn sidebar_focus_display_row(&self) -> Option<usize> {
        let position = self.sidebar_focus_target_position(self.sidebar_focus?)?;
        self.sidebar_cache
            .borrow()
            .focus_targets
            .get(position)
            .map(|(_, display_row)| *display_row)
    }

    /// Returns how many times the grouped sidebar cache has been rebuilt.
    #[must_use]
    pub fn sidebar_cache_rebuilds(&self) -> u64 {
        self.sidebar_cache.borrow().rebuild_count
    }

    /// Increments the branch-map generation counter and marks the inspector branch-map cache dirty.
    pub fn invalidate_branch_map_cache(&mut self) {
        self.branch_map_generation = self.branch_map_generation.saturating_add(1);
        self.branch_map_cache.get_mut().valid = false;
    }

    /// Drops the cached inspector branch-map nodes immediately (used when switching or
    /// closing conversations so old `SubtreeNode` allocations are not retained while the
    /// inspector is closed).
    pub fn clear_branch_map_cache(&mut self) {
        self.branch_map_generation = self.branch_map_generation.saturating_add(1);
        self.branch_map_cache.get_mut().clear();
    }

    /// Clears per-conversation disclosure sets, stale in-chat find match buffers, and
    /// cached branch-map nodes when switching away from or closing a conversation.
    fn clear_per_conversation_ephemeral_state(&mut self) {
        self.expanded_reasoning.clear();
        self.expanded_tool_outputs.clear();
        self.expanded_tool_args.clear();
        self.in_chat_find_auto_expanded_reasoning.clear();
        if !self.in_chat_find_open {
            self.in_chat_find_matches.clear();
            self.in_chat_find_matches.shrink_to_fit();
            self.in_chat_find_matches_by_message.clear();
            self.in_chat_find_matches_by_message.shrink_to_fit();
            self.in_chat_find_matched_rows.clear();
            self.in_chat_find_matched_rows.shrink_to_fit();
            self.in_chat_find_current = 0;
        }
        self.clear_branch_map_cache();
    }

    /// Returns the monotonic generation counter for inspector branch-map topology.
    #[must_use]
    pub const fn branch_map_generation(&self) -> u64 {
        self.branch_map_generation
    }

    fn ensure_branch_map_cache(&self) {
        let is_fresh = self.branch_map_cache.borrow().is_fresh_for(self);
        if !is_fresh {
            self.branch_map_cache.borrow_mut().rebuild_from(self);
        }
    }

    /// Returns the cached whole-tree inspector branch map and its fork count in `O(1)` time
    /// on cache hits. Callers must virtualize: there is one row per message in the tree.
    #[must_use]
    pub fn cached_branch_map(&self) -> (Arc<Vec<BranchMapRow>>, usize) {
        self.ensure_branch_map_cache();
        let cache = self.branch_map_cache.borrow();
        (Arc::clone(&cache.rows), cache.fork_count)
    }

    /// Row index of the active leaf within [`Self::cached_branch_map`].
    #[must_use]
    pub fn branch_map_active_leaf_row(&self) -> Option<usize> {
        self.ensure_branch_map_cache();
        self.branch_map_cache.borrow().active_leaf_row
    }

    /// Returns how many times the inspector branch-map cache has been rebuilt.
    #[must_use]
    pub fn branch_map_cache_rebuilds(&self) -> u64 {
        self.branch_map_cache.borrow().rebuild_count
    }

    fn ensure_active_path_cache(&self) {
        let is_fresh = self
            .active_path_cache
            .borrow()
            .is_fresh_for(self.active_tree.as_ref());
        if !is_fresh {
            self.active_path_cache
                .borrow_mut()
                .rebuild_from(self.active_tree.as_ref());
        }
    }

    /// Returns the cached [`ActivePathNode`] at `row_ix` along the active branch in `O(1)` time.
    #[must_use]
    pub fn active_path_node(&self, row_ix: usize) -> Option<ActivePathNode> {
        self.ensure_active_path_cache();
        self.active_path_cache.borrow().nodes.get(row_ix).copied()
    }

    /// Returns the `O(1)` cached row index of `message_id` on the active branch, if present.
    #[must_use]
    pub fn active_row_index(&self, message_id: MessageId) -> Option<usize> {
        self.ensure_active_path_cache();
        self.active_path_cache
            .borrow()
            .row_index_by_id
            .get(&message_id)
            .copied()
    }

    /// Returns the cached row index of the first message on the active path with multiple siblings.
    #[must_use]
    pub fn first_branched_row(&self) -> Option<usize> {
        self.ensure_active_path_cache();
        self.active_path_cache.borrow().first_branched_row
    }

    /// Returns the cached first pending [`ToolCallId`] along the active path, if any.
    #[must_use]
    pub fn first_pending_tool_call_id(&self) -> Option<ToolCallId> {
        self.ensure_active_path_cache();
        self.active_path_cache
            .borrow()
            .first_pending_tool_call
            .map(|(_, tc_id)| tc_id)
    }

    /// Returns the cached aggregated token usage and USD cost along the active branch in `O(1)` time.
    #[must_use]
    pub fn active_path_usage_and_cost(&self) -> (TokenUsage, f64) {
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        (cache.active_usage, cache.active_cost_usd)
    }

    /// Counts the replies of the active branch that its session cost leaves out, because their
    /// cost is unknown.
    #[must_use]
    pub fn active_path_unknown_costs(&self) -> usize {
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        cache.active_unknown_costs
    }

    /// Returns the cached estimated history tokens along the active branch in `O(1)` time.
    #[must_use]
    pub fn active_history_tokens(&self) -> usize {
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        let rule = self.image_token_rule();
        cache
            .history_images
            .iter()
            .fold(cache.history_tokens, |total, &id| {
                total.saturating_add(self.context_gauge.image_tokens(id, rule))
            })
    }

    /// Documented limits for one request to the active provider and model.
    #[must_use]
    pub fn active_request_limits(&self) -> RequestLimits {
        // A restored draft can go to another model than that of the window.
        let selection = self.composer_model();
        let provider = selection.provider;
        let provider_id = self.request_card_id(&selection);
        let base_url = self
            .providers
            .iter()
            .find(|config| Some(config.id) == provider_id)
            .map_or(provider.default_base_url(), |config| {
                config.base_url.as_str()
            });
        let context_window = self
            .model_info(provider, &selection.model_id)
            .filter(|model| model.provider_kind == provider)
            .map(|model| model.context_window);
        request_limits(provider, base_url, context_window)
    }

    /// Images of the messages that the next turn replays: all of the active branch, or those
    /// before the message being edited.
    fn replayed_images(&self) -> ImageUsage {
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        self.editing_message_id
            .and_then(|id| cache.row_index_by_id.get(&id))
            .map_or_else(
                || cache.images_before_row.last(),
                |row| cache.images_before_row.get(*row),
            )
            .copied()
            .unwrap_or_default()
    }

    /// Number and total size of the images in the composer, or `None` when it has none and all
    /// earlier images fit into the next request.
    #[must_use]
    pub fn composer_image_total(&self) -> Option<ComposerImageTotal> {
        let images = || {
            self.composer_attachments
                .iter()
                .filter(|attachment| attachment.kind == AttachmentKind::Image)
        };
        let count = images().count();
        // A text-only model gets no earlier image, and the user is told so on its own. An
        // image model gets only the prompt.
        let model = self.composer_model();
        let replayed = if self.active_model_vision_support() == Some(false)
            || self.is_image_model(model.provider, &model.model_id)
        {
            ImageUsage::default()
        } else {
            self.replayed_images()
        };
        if count == 0 && replayed.images == 0 {
            return None;
        }
        let new_images = ImageUsage::of_new(&self.composer_attachments);
        let is_over_limit = !self
            .active_request_limits()
            .allows(replayed.plus(new_images));
        (count > 0 || is_over_limit).then(|| ComposerImageTotal {
            count,
            size_bytes: images().map(|image| image.size_bytes).sum(),
            is_over_limit,
        })
    }

    /// Adds `attachment` to the composer, or tells the user why one more does not fit into a
    /// request to the active provider. Returns whether it was added.
    pub fn attach_to_composer(&mut self, attachment: Attachment) -> bool {
        let limits = self.active_request_limits();
        match limits.check_new_attachment(&self.composer_attachments, &attachment) {
            Ok(()) => {
                self.composer_attachments.push(attachment);
                true
            }
            Err(refusal) => {
                self.notify_attachment_refused(attachment.name, refusal);
                false
            }
        }
    }

    /// Shows one notification for all attachments refused in a row, because a drop or paste
    /// can hold hundreds.
    pub(crate) fn notify_attachment_refused(&mut self, name: String, refusal: AttachmentRefusal) {
        const KEY: &str = "attachment-refused";
        const MAX_NAMED: usize = 3;

        let is_showing = self
            .notifications
            .iter()
            .any(|toast| toast.key.as_deref() == Some(KEY));
        if !is_showing {
            self.refused_attachments.clear();
        }
        self.refused_attachments.push(name);
        let mut names: Vec<String> = self
            .refused_attachments
            .iter()
            .take(MAX_NAMED)
            .map(|name| format!("`{name}`"))
            .collect();
        if self.refused_attachments.len() > MAX_NAMED {
            names.push(format!(
                "{} more",
                self.refused_attachments.len() - MAX_NAMED
            ));
        }
        self.upsert_keyed_notification(
            KEY,
            NotificationLevel::Warning,
            "Attachment Not Added",
            format!(
                "{} did not fit: with {}, {refusal}.",
                names.join(", "),
                self.active_provider.display_name()
            ),
            Some(default_toast_duration_ms(NotificationLevel::Warning)),
        );
    }

    /// Number of times a stream delta had to scan a whole message to start its running token
    /// estimate (diagnostic/test metric). Stays at one per uninterrupted response.
    #[must_use]
    pub fn streaming_token_scans(&self) -> u64 {
        self.active_path_cache.borrow().streaming_token_scans
    }

    /// Marks `conversation_id` as actively compacting and updates [`Self::compaction_in_progress`].
    pub fn begin_compaction(&mut self, conversation_id: ConversationId) {
        self.compacting_conversation_id = Some(conversation_id);
        self.sync_compaction_in_progress();
    }

    /// Synchronizes [`Self::compaction_in_progress`] with whether the currently viewed
    /// conversation is the one undergoing compaction.
    pub fn sync_compaction_in_progress(&mut self) {
        let active_id = self.active_tree.as_ref().map(|t| t.conversation().id);
        self.compaction_in_progress = self.compacting_conversation_id.is_some()
            && active_id == self.compacting_conversation_id;
    }

    /// Returns how many times the active-path cache has been rebuilt.
    #[must_use]
    pub fn active_path_cache_rebuilds(&self) -> u64 {
        self.active_path_cache.borrow().rebuild_count
    }

    /// Returns the ordered messages along the active branch of the selected conversation.
    #[must_use]
    pub fn active_messages(&self) -> Vec<&Message> {
        let Some(tree) = self.active_tree.as_ref() else {
            return Vec::new();
        };
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        let mut out = Vec::with_capacity(cache.nodes.len());
        for node in &cache.nodes {
            if let Some(msg) = tree.get(node.message_id) {
                out.push(msg);
            }
        }
        out
    }

    /// Extracts all reviewable artifacts along the active conversation branch.
    #[must_use]
    pub fn branch_artifacts(&self) -> Vec<ArtifactHistory> {
        let Some(tree) = self.active_tree.as_ref() else {
            return Vec::new();
        };
        extract_tree_artifacts(tree)
    }

    /// Resolves the active [`ArtifactHistory`] from a precomputed branch artifact list,
    /// avoiding redundant tree scans during rendering.
    #[must_use]
    pub fn active_artifact_in(&self, branch: &[ArtifactHistory]) -> Option<ArtifactHistory> {
        if let Some(ref target_id) = self.artifact_pane.selected_artifact_id {
            if let Some(found) = branch.iter().find(|h| h.id == *target_id) {
                return Some(found.clone());
            }
            if let Some(ref ad_hoc) = self.artifact_pane.ad_hoc_artifact
                && ad_hoc.id == *target_id
            {
                return Some(ad_hoc.clone());
            }
        }
        if let Some(ref ad_hoc) = self.artifact_pane.ad_hoc_artifact {
            return Some(ad_hoc.clone());
        }
        branch.last().cloned()
    }

    /// Returns the currently selected [`ArtifactHistory`] for the side pane,
    /// falling back to the ad-hoc opened block or the latest branch artifact.
    #[must_use]
    pub fn active_artifact(&self) -> Option<ArtifactHistory> {
        let branch = self.branch_artifacts();
        self.active_artifact_in(&branch)
    }

    /// Resolves the active [`ArtifactHistory`] paired with its clamped selected
    /// [`ArtifactRevision`] from a precomputed branch artifact list.
    #[must_use]
    pub fn active_artifact_revision_in(
        &self,
        branch: &[ArtifactHistory],
    ) -> Option<(ArtifactHistory, ArtifactRevision)> {
        let history = self.active_artifact_in(branch)?;
        if history.revisions.is_empty() {
            return None;
        }
        let idx = self
            .artifact_pane
            .selected_version_idx
            .min(history.revisions.len().saturating_sub(1));
        let rev = history.revisions.get(idx)?.clone();
        Some((history, rev))
    }

    /// Returns the active [`ArtifactHistory`] paired with its clamped selected [`ArtifactRevision`].
    #[must_use]
    pub fn active_artifact_revision(&self) -> Option<(ArtifactHistory, ArtifactRevision)> {
        let branch = self.branch_artifacts();
        self.active_artifact_revision_in(&branch)
    }

    /// Keeps the pane on the opened snippet when its artifact was joined to an earlier one.
    ///
    /// An unnamed block has its own artifact while its reply is generated and can become a
    /// revision of an earlier artifact when the reply ends.
    fn follow_joined_artifact(&mut self) {
        let Some(target_id) = self.artifact_pane.selected_artifact_id.as_deref() else {
            return;
        };
        let branch = self.branch_artifacts();
        if branch.iter().any(|h| h.id == target_id) {
            return;
        }
        let joined = branch.iter().find_map(|h| {
            h.revision_index_for_unnamed_id(target_id)
                .map(|idx| (h.id.clone(), idx))
        });
        if let Some((id, idx)) = joined {
            self.artifact_pane.selected_artifact_id = Some(id);
            self.artifact_pane.selected_version_idx = idx;
        }
    }

    /// Reconciles Artifact Pane selection and view mode after a branch switch or
    /// same-conversation reload so stale ad-hoc blocks, line selections, revision
    /// indices, or unsupported view modes never persist.
    pub fn reconcile_artifact_pane_for_active_branch(&mut self) {
        self.artifact_pane.ad_hoc_artifact = None;
        self.artifact_pane.dropdown_open = false;
        self.artifact_pane.active_hunk_idx = 0;
        self.artifact_pane.clear_selection();
        self.follow_joined_artifact();

        let branch = self.branch_artifacts();
        if let Some(ref target_id) = self.artifact_pane.selected_artifact_id
            && !branch.iter().any(|h| h.id == *target_id)
        {
            self.artifact_pane.selected_artifact_id = None;
            self.artifact_pane.selected_version_idx = 0;
        }

        if let Some((history, rev)) = self.active_artifact_revision_in(&branch) {
            let clamped_idx = self
                .artifact_pane
                .selected_version_idx
                .min(history.revisions.len().saturating_sub(1));
            self.artifact_pane.selected_version_idx = clamped_idx;
            let can_diff = history.can_diff(clamped_idx);
            self.artifact_pane.view_mode = ArtifactPaneState::effective_view_mode(
                self.artifact_pane.view_mode,
                can_diff,
                rev.supports_preview(),
            );
        } else {
            self.artifact_pane.selected_version_idx = 0;
            self.artifact_pane.view_mode = ArtifactViewMode::Code;
        }
    }

    /// Cycles the Artifact Pane view mode across the modes supported by the active revision.
    pub fn cycle_artifact_view_mode(&mut self) {
        let Some((history, rev)) = self.active_artifact_revision() else {
            return;
        };
        let idx = self
            .artifact_pane
            .selected_version_idx
            .min(history.revisions.len().saturating_sub(1));
        let can_diff = history.can_diff(idx);
        let can_preview = rev.supports_preview();

        let mut modes = vec![ArtifactViewMode::Code];
        if can_diff {
            modes.push(ArtifactViewMode::UnifiedDiff);
            modes.push(ArtifactViewMode::SplitDiff);
        }
        if can_preview {
            modes.push(ArtifactViewMode::Preview);
        }

        let current_pos = modes
            .iter()
            .position(|m| *m == self.artifact_pane.view_mode)
            .unwrap_or(0);
        let next_pos = (current_pos + 1) % modes.len();
        if let Some(&next) = modes.get(next_pos) {
            self.artifact_pane.view_mode = next;
            self.artifact_pane.active_hunk_idx = 0;
        }
    }

    /// Moves to the previous (`delta < 0`) or next (`delta > 0`) revision of the active artifact.
    pub fn step_artifact_version(&mut self, delta: isize) {
        let Some(history) = self.active_artifact() else {
            return;
        };
        let count = history.revisions.len();
        if count <= 1 {
            return;
        }
        let cur = self
            .artifact_pane
            .selected_version_idx
            .min(count.saturating_sub(1));
        let next = if delta < 0 {
            cur.saturating_sub(delta.unsigned_abs())
        } else {
            cur.saturating_add(delta as usize)
                .min(count.saturating_sub(1))
        };
        self.artifact_pane.selected_version_idx = next;
        self.artifact_pane.active_hunk_idx = 0;
        self.artifact_pane.clear_selection();
        if matches!(
            self.artifact_pane.view_mode,
            ArtifactViewMode::UnifiedDiff | ArtifactViewMode::SplitDiff
        ) && !history.can_diff(next)
        {
            self.artifact_pane.view_mode = ArtifactViewMode::Code;
        }
    }

    /// Steps to the previous (`delta < 0`) or next (`delta > 0`) diff hunk in the active artifact.
    pub fn step_diff_hunk(&mut self, delta: isize) {
        let Some((history, _)) = self.active_artifact_revision() else {
            return;
        };
        let idx = self
            .artifact_pane
            .selected_version_idx
            .min(history.revisions.len().saturating_sub(1));
        let hunks = history.hunks_for_revision(idx, DEFAULT_DIFF_CONTEXT_LINES);
        if hunks.is_empty() {
            self.artifact_pane.active_hunk_idx = 0;
            return;
        }
        let last = hunks.len().saturating_sub(1);
        let cur = self.artifact_pane.active_hunk_idx.min(last);
        self.artifact_pane.active_hunk_idx = if delta < 0 {
            if cur == 0 { last } else { cur - 1 }
        } else if cur >= last {
            0
        } else {
            cur + 1
        };
    }

    /// Returns the number of rows currently rendered in the active chat thread in `O(1)` time.
    #[must_use]
    pub fn active_message_count(&self) -> usize {
        self.ensure_active_path_cache();
        self.active_path_cache.borrow().nodes.len()
    }

    /// Returns the active conversation's ID, if a conversation is currently loaded.
    #[must_use]
    pub fn active_conversation_id(&self) -> Option<ConversationId> {
        self.active_tree.as_ref().map(|t| t.conversation().id)
    }

    /// Conversation to reload after this window missed engine events.
    ///
    /// Prefers a selection still in flight: reloading the old active conversation
    /// instead would supersede that selection and lose the user's click.
    #[must_use]
    pub fn resync_conversation_id(&self) -> Option<ConversationId> {
        self.pending_conversation_id
            .or_else(|| self.active_conversation_id())
    }

    /// Starts a resync after this window missed engine events and returns the conversation
    /// to reload. If that is not the open one, the open one is remembered for
    /// [`Self::take_deferred_resync`].
    pub fn begin_lag_resync(&mut self) -> Option<ConversationId> {
        let target = self.resync_conversation_id();
        self.unrefreshed_conversation_id = self
            .active_conversation_id()
            .filter(|open_id| Some(*open_id) != target);
        target
    }

    /// Returns the open conversation that a lag resync skipped, once this window no longer
    /// waits for another one. Loading it any earlier would supersede the awaited selection
    /// or send a queued first message to the wrong conversation.
    pub fn take_deferred_resync(&mut self) -> Option<ConversationId> {
        if self.pending_conversation_id.is_some() {
            return None;
        }
        self.unrefreshed_conversation_id
            .take()
            .filter(|id| self.active_conversation_id() == Some(*id))
    }

    /// Returns the active conversation title, or `"New chat"` when empty.
    #[must_use]
    pub fn active_conversation_title(&self) -> &str {
        self.active_tree
            .as_ref()
            .map_or("New chat", |tree| tree.conversation().title.as_str())
    }

    /// Returns `true` if a reply is pending or streaming on any branch of the active conversation.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.streaming_message_id().is_some()
    }

    /// Returns the currently streaming message ID, if any.
    ///
    /// Prefers a message on the active path, then falls back to a reply still generating on
    /// another branch so Stop keeps working after the user navigates away from it.
    #[must_use]
    pub fn streaming_message_id(&self) -> Option<MessageId> {
        let tree = self.active_tree.as_ref()?;
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        cache
            .nodes
            .iter()
            .rev()
            .find(|node| {
                tree.get(node.message_id).is_some_and(|msg| {
                    matches!(
                        msg.status,
                        MessageStatus::Pending | MessageStatus::Streaming
                    )
                })
            })
            .map(|node| node.message_id)
            .or_else(|| {
                cache.generating_message_id.filter(|&message_id| {
                    tree.get(message_id)
                        .is_some_and(|msg| msg.status.is_in_progress())
                })
            })
    }

    /// Returns the reply generating on a branch other than the viewed one, with the active-path
    /// row whose `< 2/3 >` sibling group leads to it.
    #[must_use]
    pub fn generating_branch(&self) -> Option<(usize, &Message)> {
        let tree = self.active_tree.as_ref()?;
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        let row = cache.generating_branch_row?;
        let msg = tree.get(cache.generating_message_id?)?;
        msg.status.is_in_progress().then_some((row, msg))
    }

    /// Returns `(conversation_id, message_id, tool_call_id)` for the first pending
    /// tool approval along the active branch, matching the primary approval card in
    /// the chat thread.
    #[must_use]
    pub fn first_pending_tool_call(&self) -> Option<(ConversationId, MessageId, ToolCallId)> {
        let conv_id = self.active_tree.as_ref()?.conversation().id;
        self.ensure_active_path_cache();
        self.active_path_cache
            .borrow()
            .first_pending_tool_call
            .map(|(msg_id, tc_id)| (conv_id, msg_id, tc_id))
    }

    /// Returns `true` when an interactive pending tool-approval card is active in Chat
    /// mode and not obscured by a modal overlay.
    #[must_use]
    pub fn has_active_pending_approval(&self) -> bool {
        !self.standalone_quick_ask
            && !self.quick_ask_open
            && self.mode == AppMode::Chat
            && !self.command_palette_open
            && !self.global_search_open
            && !self.keyboard_cheatsheet_open
            && self.pending_delete.is_none()
            && self.folder_ui.editor.is_none()
            && !self.notification_history_open
            && self.model_picker_target.is_none()
            && self.first_pending_tool_call().is_some()
    }

    /// Looks up the active [`ModelInfo`] from the loaded catalog.
    #[must_use]
    pub fn active_model_info(&self) -> Option<&ModelInfo> {
        self.model_info(self.active_provider, &self.active_model_id)
    }

    fn model_info(&self, provider: ProviderKind, model_id: &str) -> Option<&ModelInfo> {
        self.models
            .iter()
            .find(|m| m.id == model_id && m.provider_kind == provider)
            .or_else(|| self.models.iter().find(|m| m.id == model_id))
    }

    /// Returns whether the model of the next message accepts images, or `None` when unknown.
    ///
    /// Mirrors the engine: only the selected provider's own answers count, from this session or
    /// an earlier one, and then the model name. `models` mixes several providers, which can serve
    /// different models under the same id, so it is used only while no provider is selected.
    #[must_use]
    pub fn active_model_vision_support(&self) -> Option<bool> {
        let model = self.composer_model();
        let model_id = model.model_id.as_str();
        let provider_id = self.request_card_id(&model);
        let known = match provider_id {
            Some(pid) => self
                .models_by_provider_id
                .get(&pid)
                .and_then(|models| models.iter().find(|m| m.id == model_id))
                .and_then(|m| m.supports_vision)
                .or_else(|| self.saved_model_vision.get(&pid)?.get(model_id).copied()),
            None if model.provider != ProviderKind::OpenAiCompatible => self
                .models
                .iter()
                .find(|m| m.id == model_id && m.provider_kind == model.provider)
                .and_then(|m| m.supports_vision),
            None => None,
        };
        known.or_else(|| vision_support_by_name(model.provider, model_id))
    }

    /// Returns `true` when images are staged and the active model is known to be text-only.
    /// Models with unknown vision support never count as text-only.
    #[must_use]
    pub fn staged_images_unsupported(&self) -> bool {
        self.composer_attachments
            .iter()
            .any(Attachment::has_image_data)
            && self.active_model_vision_support() == Some(false)
    }

    /// Explains why connected MCP tools are not sent with the next message, or returns `None`
    /// when they are sent or when there are none.
    #[must_use]
    pub fn unsent_mcp_tools_notice(&self) -> Option<String> {
        let count = self.connected_mcp_tool_count();
        if count == 0 {
            return None;
        }
        let tools = if count == 1 { "tool is" } else { "tools are" };
        if !self.model_params.tools_enabled {
            return Some(format!("Tools are off; {count} MCP {tools} not sent"));
        }
        self.active_model_lacks_tools().then(|| {
            format!(
                "This model can't use tools; {count} MCP {tools} not sent. \
                 If you updated the model, refresh the provider's models in Settings."
            )
        })
    }

    /// Whether the engine leaves tools out for the selected model: its server refused them, or
    /// its listing says no. Mirrors the engine's `model_lacks_tools`.
    fn active_model_lacks_tools(&self) -> bool {
        let model = self.composer_model();
        // A card that is gone must not be answered for by another one of its kind.
        let provider_id = self.request_card_id(&model).or(model.provider_id);
        let refused = self.tool_refusals.iter().any(|refusal| {
            refusal.model_id == model.model_id
                && provider_id.map_or(refusal.provider == model.provider, |id| {
                    refusal.provider_id == id
                })
        });
        if refused {
            return true;
        }
        let own = provider_id
            .and_then(|id| self.models_by_provider_id.get(&id))
            .and_then(|models| models.iter().find(|m| m.id == model.model_id));
        // Custom endpoints are different servers, so another one's listing says nothing.
        own.or_else(|| {
            self.models.iter().find(|m| {
                m.id == model.model_id
                    && m.provider_kind == model.provider
                    && m.provider_kind != ProviderKind::OpenAiCompatible
            })
        })
        .is_some_and(|listed| !listed.supports_tools)
    }

    /// The card that a request with `model` goes to, or `None` if that is unclear.
    fn request_card_id(&self, model: &ModelSelection) -> Option<ProviderId> {
        // Nothing can be sent yet, so only the display depends on this.
        if !self.is_everything_loaded() {
            return model.provider_id;
        }
        self.card_for_request(
            model.provider_id,
            model.provider,
            &model.model_id,
            self.model_params.local_only,
        )
        .ok()
        .flatten()
    }

    /// Returns `true` when prompts sent to this model produce images, according to
    /// the loaded catalog or, when the model is not listed, its id.
    #[must_use]
    pub fn is_image_model(&self, provider: ProviderKind, model_id: &str) -> bool {
        self.models
            .iter()
            .find(|m| m.provider_kind == provider && m.id == model_id)
            .map_or_else(
                || is_image_generation_model(model_id),
                |m| m.supports_image_output,
            )
    }

    /// Resolves which model answers `/image`: the active model when it generates
    /// images, else the first image model of the active provider, else the first one
    /// of any other configured provider.
    #[must_use]
    pub fn image_generation_target(&self) -> Option<(Option<ProviderId>, ProviderKind, String)> {
        let model = self.composer_model();
        if self.is_image_model(model.provider, &model.model_id) {
            return Some((model.provider_id, model.provider, model.model_id));
        }
        let options = self.model_picker_options();
        let local_only = self.stays_on_this_computer();
        let usable = || {
            options.iter().filter(move |opt| {
                opt.supports_image_output
                    && opt.is_configured
                    && (!local_only || self.is_local_card(opt.provider_id, opt.provider))
            })
        };
        usable()
            .find(|opt| {
                opt.provider == model.provider
                    && (model.provider_id.is_none() || opt.provider_id == model.provider_id)
            })
            .or_else(|| usable().next())
            .map(|opt| (opt.provider_id, opt.provider, opt.model_id.clone()))
    }

    /// Returns `true` while the chat may only be sent to this computer, or a local model is used
    /// under a preset made for local models. `/image` must not pick a hosted model then.
    #[must_use]
    pub fn stays_on_this_computer(&self) -> bool {
        self.model_params.local_only
            || (self.active_provider.is_local()
                && self
                    .active_preset()
                    .and_then(|preset| preset.default_provider)
                    .is_some_and(|kind| kind.is_local()))
    }

    /// Whether requests to this card stay on this computer or the local network.
    fn is_local_card(&self, provider_id: Option<ProviderId>, kind: ProviderKind) -> bool {
        provider_id
            .and_then(|id| self.providers.iter().find(|card| card.id == id))
            .map_or(kind.is_local(), |card| {
                card.endpoint_class() == EndpointClass::Local
            })
    }

    /// Returns `true` when sending `draft` asks for a picture: through `/image`, or because
    /// an image model is selected.
    #[must_use]
    pub fn draft_makes_image(&self, draft: &str) -> bool {
        let model = self.composer_model();
        is_image_command(draft) || self.is_image_model(model.provider, &model.model_id)
    }

    /// Resolves the image model that `draft` goes to, or `None` when the draft is not for a
    /// picture or no image model is available.
    #[must_use]
    pub fn draft_image_target(
        &self,
        draft: &str,
    ) -> Option<(Option<ProviderId>, ProviderKind, String)> {
        if is_image_command(draft) {
            return self.composer_image_target();
        }
        self.draft_makes_image(draft).then(|| {
            let model = self.composer_model();
            (model.provider_id, model.provider, model.model_id)
        })
    }

    /// Says what a picture request made from `draft` sends, and to whom. Returns `None` when
    /// `draft` does not ask for a picture or nothing can answer it.
    #[must_use]
    pub fn image_send_summary(&self, draft: &str) -> Option<String> {
        let (provider_id, provider, model_id) = self.draft_image_target(draft)?;
        let provider_label = provider_id
            .and_then(|id| self.providers.iter().find(|cfg| cfg.id == id))
            .map_or_else(
                || provider.display_name().to_owned(),
                |cfg| cfg.display_name.clone(),
            );
        let model_label = self
            .models
            .iter()
            .find(|m| m.provider_kind == provider && m.id == model_id)
            .map_or(model_id.as_str(), |m| m.display_name.as_str());
        let attached = match self.composer_attachments.len() {
            0 => String::new(),
            1 => " and 1 attachment".to_owned(),
            n => format!(" and {n} attachments"),
        };
        Some(format!(
            "Sends only this prompt{attached} to {provider_label} ({model_label}), not the rest of the chat."
        ))
    }

    /// Resolves the model that regenerates `message`.
    ///
    /// This is the active model, except that a reply produced by an image model goes
    /// back to that model. `/image` does not change the active model, so using it here
    /// would answer the image prompt with text.
    ///
    /// Returns `None` if that model is hosted and the active preset keeps the chat on this
    /// computer. Nothing may be sent then: see
    /// [`notify_no_local_image_model`](Self::notify_no_local_image_model).
    #[must_use]
    pub fn regenerate_target(
        &self,
        message: &Message,
    ) -> Option<(Option<ProviderId>, ProviderKind, String)> {
        if let (Some(provider), Some(model_id)) = (message.provider_id, message.model_id.as_deref())
            && self.is_image_model(provider, model_id)
            && !self.is_image_model(self.active_provider, &self.active_model_id)
        {
            let provider_id = self.provider_id_for_model(provider, model_id);
            if self.stays_on_this_computer() && !self.is_local_card(provider_id, provider) {
                return None;
            }
            return Some((provider_id, provider, model_id.to_owned()));
        }
        Some((
            self.active_provider_id,
            self.active_provider,
            self.active_model_id.clone(),
        ))
    }

    /// Tells the user why a preset that keeps the chat on this computer makes no picture.
    pub fn notify_no_local_image_model(&mut self) {
        self.push_notification(
            NotificationLevel::Warning,
            "No Image Model",
            "This preset keeps your chat on this computer, and no local image model is available. Select another preset to use a hosted one.",
        );
    }

    /// Returns the image model that answered user message `message_id` on the active
    /// branch, when the selected chat model would answer an edit of it with text.
    fn image_model_behind_reply(&self, message_id: MessageId) -> Option<(ProviderKind, String)> {
        let tree = self.active_tree.as_ref()?;
        let reply = tree
            .current_active_path()
            .into_iter()
            .find(|m| m.parent_id == Some(message_id))?;
        let (provider, model_id) = (reply.provider_id?, reply.model_id.as_deref()?);
        (self.is_image_model(provider, model_id)
            && !self.is_image_model(self.active_provider, &self.active_model_id))
        .then(|| (provider, model_id.to_owned()))
    }

    /// Text that the composer shows when `message` is edited.
    ///
    /// `/image a red kite` is stored as `a red kite`. The command is put back here, so
    /// that the edit goes to an image model again and the user can see that it will.
    #[must_use]
    pub fn composer_text_for_edit(&self, message: &Message) -> String {
        if self.image_model_behind_reply(message.id).is_some() {
            format!("/image {}", message.content)
        } else {
            message.content.clone()
        }
    }

    /// Resolves which model answers `/image` in the composer: while a message is being
    /// edited, the image model that answered it if that is still configured, else
    /// [`image_generation_target`](Self::image_generation_target).
    #[must_use]
    pub fn composer_image_target(&self) -> Option<(Option<ProviderId>, ProviderKind, String)> {
        self.editing_message_id
            .and_then(|id| self.image_model_behind_reply(id))
            .and_then(|(provider, model_id)| {
                self.model_picker_options()
                    .into_iter()
                    .find(|opt| {
                        opt.is_configured
                            && opt.provider == provider
                            && opt.model_id == model_id
                            && (self.is_local_card(opt.provider_id, provider)
                                || !self.stays_on_this_computer())
                    })
                    .map(|opt| (opt.provider_id, opt.provider, opt.model_id))
            })
            .or_else(|| self.image_generation_target())
    }

    /// Returns a compact display label for the currently selected model.
    #[must_use]
    pub fn active_model_short_name(&self) -> String {
        self.model_short_name(&self.window_model())
    }

    /// Returns a compact display label for `model`.
    pub(crate) fn model_short_name(&self, model: &ModelSelection) -> String {
        self.model_info(model.provider, &model.model_id)
            .map_or_else(
                || short_model_label(&model.model_id),
                |m| m.display_name.clone(),
            )
    }

    /// The model selected for this window.
    pub(crate) fn window_model(&self) -> ModelSelection {
        ModelSelection {
            provider_id: self.active_provider_id,
            provider: self.active_provider,
            model_id: self.active_model_id.clone(),
        }
    }

    /// The model the message in the composer is sent to: the one a restored draft was written
    /// for, else the window's.
    ///
    /// The active preset is checked on every call rather than once on restore, because another
    /// window can switch it while the draft waits.
    pub(crate) fn composer_model(&self) -> ModelSelection {
        self.composer_draft_model
            .as_ref()
            .filter(|model| !self.is_kept_local_from(model))
            .cloned()
            .unwrap_or_else(|| self.window_model())
    }

    /// Whether the chat may only be sent to this computer and `model` is hosted.
    fn is_kept_local_from(&self, model: &ModelSelection) -> bool {
        self.model_params.local_only
            && matches!(
                self.card_for_request(model.provider_id, model.provider, &model.model_id, true),
                Err(ProviderChoiceError::NotLocal(_))
            )
    }

    /// Tells the user which model a restored draft goes to when that is not obvious: it differs
    /// from the window's model, or the active preset does not allow it.
    pub(crate) fn composer_draft_model_notice(&self) -> Option<String> {
        let window_model = self.window_model();
        let draft_model = self
            .composer_draft_model
            .as_ref()
            .filter(|model| **model != window_model)?;
        let describe = |model: &ModelSelection| {
            let provider = self
                .providers
                .iter()
                .find(|config| Some(config.id) == model.provider_id)
                .map_or_else(
                    || model.provider.display_name(),
                    |config| config.display_name.as_str(),
                );
            format!("{} ({provider})", self.model_short_name(model))
        };
        let draft_label = describe(draft_model);
        let window_label = describe(&window_model);
        Some(if self.is_kept_local_from(draft_model) {
            let name = self
                .nameable_preset()
                .map_or("Local only", |preset| preset.name.as_str());
            format!("{name} is on, so this message goes to {window_label}, not to {draft_label}.")
        } else {
            format!("Only this message goes to {draft_label}. Later messages go to {window_label}.")
        })
    }

    /// A window in which the stored providers, presets and preferences have arrived.
    #[cfg(test)]
    pub(crate) fn loaded() -> Self {
        Self {
            providers_loaded: true,
            presets_loaded: true,
            preferences_hydrated: true,
            ..Self::default()
        }
    }

    /// Returns the currently selected assistant preset, if any.
    #[must_use]
    pub fn active_preset(&self) -> Option<&AssistantPreset> {
        let id = self.active_preset_id?;
        self.presets.iter().find(|p| p.id == id)
    }

    /// State of the MCP button in the composer, derived from the servers so that it is
    /// right after a restart and in every window.
    #[must_use]
    pub fn composer_mcp_status(&self) -> ComposerMcpStatus {
        let servers = self.mcp_servers.iter().map(|(config, _)| config);
        let enabled = servers.clone().filter(|config| config.enabled).count();
        if enabled > 0 {
            return ComposerMcpStatus::On { servers: enabled };
        }
        let paused = servers
            .filter(|config| self.mcp_paused_servers.contains(&config.id))
            .count();
        if paused > 0 {
            ComposerMcpStatus::Paused { servers: paused }
        } else {
            ComposerMcpStatus::NoneEnabled
        }
    }

    /// The active preset as commands name it. Until the stored presets arrive, the ones shown
    /// are only the built-in list.
    #[must_use]
    pub fn active_preset_for_command(&self) -> ActivePreset {
        self.preset_for_command(self.active_preset_id)
    }

    /// Names the preset `id` in a command. "No preset" lifts the limit on MCP servers, so it is
    /// said only when it is known.
    pub(crate) fn preset_for_command(&self, id: Option<PresetId>) -> ActivePreset {
        // An open chat names its own preset, whatever is loaded.
        if !self.presets_loaded && self.workspace_selection.is_none() {
            return ActivePreset::Unknown;
        }
        id.map_or(ActivePreset::None, ActivePreset::Id)
    }

    /// Whether the open chat or the active preset is local only, so speech and message text
    /// must not go to a hosted audio service.
    #[must_use]
    pub fn local_network_only(&self) -> bool {
        self.model_params.local_only
            || self
                .active_preset()
                .is_some_and(|preset| preset.is_local_only() || preset.stays_local())
    }

    /// Counts the tools that a message sent now can use: those of enabled and connected MCP
    /// servers that the active preset allows.
    #[must_use]
    pub fn connected_mcp_tool_count(&self) -> usize {
        self.mcp_servers
            .iter()
            .filter(|(cfg, _)| {
                cfg.enabled
                    && self
                        .active_preset()
                        .is_none_or(|preset| preset.allows_mcp_server(&cfg.id))
            })
            .map(|(_, status)| match status {
                McpServerStatus::Connected { tool_count } => *tool_count,
                _ => 0,
            })
            .sum()
    }

    /// Returns whether the right inspector is effectively collapsed for a given viewport width.
    #[must_use]
    pub fn effective_inspector_collapsed_for_width(&self, viewport_width: f32) -> bool {
        if self.inspector_collapsed {
            return true;
        }
        viewport_width < INSPECTOR_AUTO_COLLAPSE_WIDTH && !self.inspector_user_pinned_open
    }

    /// Toggles the right inspector for the given viewport width, respecting narrow auto-collapse
    /// and manual user overrides.
    pub fn toggle_inspector_for_width(&mut self, viewport_width: f32) {
        let currently_collapsed = self.effective_inspector_collapsed_for_width(viewport_width);
        // From here on the inspector is as the user wants it.
        self.artifact_pane.restore_inspector_on_close = false;
        if currently_collapsed {
            self.inspector_collapsed = false;
            self.inspector_user_pinned_open = viewport_width < INSPECTOR_AUTO_COLLAPSE_WIDTH;
        } else {
            self.inspector_collapsed = true;
            self.inspector_user_pinned_open = false;
        }
    }

    /// Synchronizes responsive inspector override state when the window is resized.
    ///
    /// Returning to a wide viewport clears any narrow-mode manual pin so that shrinking
    /// below the breakpoint later will auto-hide the inspector again.
    pub fn sync_responsive_inspector_for_width(&mut self, viewport_width: f32) {
        if viewport_width >= INSPECTOR_AUTO_COLLAPSE_WIDTH {
            self.inspector_user_pinned_open = false;
        }
    }

    /// Cycles to the next available model in the catalog.
    pub fn cycle_model(&mut self) {
        if self.models.is_empty() {
            return;
        }
        let idx = self
            .models
            .iter()
            .position(|m| m.id == self.active_model_id && m.provider_kind == self.active_provider)
            .unwrap_or(0);
        let next = &self.models[(idx + 1) % self.models.len()];
        let (provider, model_id) = (next.provider_kind, next.id.clone());
        self.select_model(provider, model_id);
    }

    /// Selects a specific model by provider and model ID.
    pub fn select_model(&mut self, provider: ProviderKind, model_id: impl Into<String>) {
        self.select_model_with_provider(None, provider, model_id);
    }

    /// Selects a specific model by provider instance ID, provider kind, and model ID. Changes
    /// nothing until everything is loaded, like every other choice of a model or preset.
    pub fn select_model_with_provider(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: impl Into<String>,
    ) {
        if !self.is_everything_loaded() {
            return;
        }
        let model_id: String = model_id.into();
        let id = self.picked_provider_id(provider_id, provider, &model_id);
        self.set_picked_provider_id(id);
        self.active_scanned_url = self.scanned_url_of_pick(id, provider, &model_id);
        self.active_provider = provider;
        self.active_model_id = model_id;
        self.commit_model_choice();
        self.sync_quick_ask_model();
    }

    /// What this window starts new chats with. An open chat has its own model and parameters.
    fn chat_settings(&self) -> ChatSettings {
        let default = self.default_selection();
        ChatSettings {
            provider_id: default.provider_id,
            provider_id_is_exact: default.provider_id_is_exact,
            model_was_picked: default.model_was_picked,
            scanned_url: default.scanned_url,
            provider: default.provider,
            model_id: default.model_id,
            is_stand_in: self.default_stand_in != StandIn::No,
            params: default.params,
        }
    }

    /// Records that the user chose the default for new chats here, so that the next save makes it
    /// the default of new windows too, even if it is what this window had before.
    pub(crate) fn note_default_was_chosen(&mut self) {
        self.saved_chat_settings = None;
    }

    /// Runs a change of the default for new chats that the user did not make, such as a repair.
    /// It is saved only if no other window has chosen a default since.
    pub(crate) fn without_choice<R>(&mut self, change: impl FnOnce(&mut Self) -> R) -> R {
        let is_unchanged = self.saved_chat_settings.as_ref() == Some(&self.chat_settings());
        let is_shared = self.saved_chat_settings == self.default_chat_settings;
        let result = change(self);
        if is_unchanged {
            self.saved_chat_settings = Some(self.chat_settings());
            if is_shared {
                self.default_chat_settings = self.saved_chat_settings.clone();
            }
        }
        result
    }

    /// Activates a preset by 1-based hotkey slot (`1..=9`), returning its [`PresetId`].
    pub fn select_preset_slot(&mut self, slot: u8) -> Option<PresetId> {
        if !self.is_everything_loaded() {
            return None;
        }
        let preset = self
            .presets
            .iter()
            .find(|p| p.hotkey_slot == Some(slot))
            .cloned()?;
        self.pick_preset(&preset);
        Some(preset.id)
    }

    /// Shows `tree`. `created_here` is for a new chat, see [`Self::adopt_selection_of_new_chat`].
    fn apply_loaded_conversation_tree(
        &mut self,
        tree: ConversationTree,
        created_here: bool,
        effect: &mut CoreEventEffect,
    ) {
        let loaded_id = tree.conversation().id;
        let switched_conversation =
            self.active_tree.as_ref().map(|t| t.conversation().id) != Some(loaded_id);
        if self.pending_conversation_id == Some(loaded_id) {
            self.pending_conversation_id = None;
            // The user opened this chat after any create still in flight, so that create must not
            // pull the window away when it finishes.
            self.pending_create_request_id = None;
        }
        self.unrefreshed_conversation_id = None;
        self.accept_initial_conversation = false;
        self.draft_knowledge_overrides.clear();
        self.active_tree = Some(tree);
        self.invalidate_message_text_cache();
        self.rebuild_active_path_cache();
        self.pending_delete_message_id = None;
        let scroll_target = self.pending_scroll_message_id.take();
        if let Some(target_id) = scroll_target
            && self.pending_scroll_may_switch_branch
            && self.active_row_index(target_id).is_none()
        {
            // Search covers every branch, so the target can be on an inactive one. Show
            // that branch right away and have the engine activate it too. The target
            // stays pending because the engine answers with another load.
            let switched = self
                .active_tree
                .as_mut()
                .is_some_and(|tree| tree.switch_to_branch(target_id).is_ok());
            if switched {
                self.rebuild_active_path_cache();
                self.pending_scroll_message_id = Some(target_id);
                effect.reveal_message = Some((loaded_id, target_id));
            }
        }
        self.touch_active_conversation_citations();
        if switched_conversation {
            self.restore_conversation_selection();
            self.adopt_selection_of_new_chat(created_here);
            self.sync_active_model();
            effect.sync_model_params = true;
            let _ = self.enforce_message_citations_cap();
            self.artifact_pane.reset_for_conversation_change();
            self.clear_per_conversation_ephemeral_state();
            effect.conversation_changed = true;
        } else {
            let previous_params = self.model_params.clone();
            self.refresh_conversation_selection();
            effect.sync_model_params = self.model_params != previous_params;
            self.reconcile_artifact_pane_for_active_branch();
        }
        let count = self.active_message_count();
        let target_row = scroll_target.and_then(|target_id| self.active_row_index(target_id));
        // Reloads of the same conversation (branch switch, finished turn) keep the edit
        // alive. Otherwise the edit text must leave the composer together with edit
        // mode, or the next send would post it as a new turn in the loaded chat.
        let edit_target_exists = self.editing_message_id.is_some_and(|id| {
            self.active_tree
                .as_ref()
                .is_some_and(|tree| tree.get(id).is_some())
        });
        if switched_conversation || !edit_target_exists {
            effect.restore_composer_text = self.end_message_edit();
        }
        if let Some(row_ix) = target_row {
            effect.scroll_to_row = Some(row_ix);
            effect.scroll_to_end = false;
        } else {
            effect.scroll_to_end = true;
        }
        self.highlighted_message_id = None;
        self.refresh_in_chat_find_matches();
        // Set last: an open find bar would otherwise move the highlight to its own match.
        if target_row.is_some() {
            self.highlighted_message_id = scroll_target;
        }
        self.sync_compaction_in_progress();
        effect.reset_scroller = Some(count);
    }

    /// Allocates a request ID for a conversation create and makes it this window's latest
    /// navigation, superseding any earlier create or selection still in flight.
    pub fn begin_create_conversation(&mut self) -> u64 {
        let request_id = next_create_conversation_request_id();
        self.pending_create_request_id = Some(request_id);
        self.pending_conversation_id = None;
        self.accept_initial_conversation = false;
        request_id
    }

    fn take_pending_send(&mut self, request_id: Option<u64>) -> Option<PendingSend> {
        let index = self
            .pending_sends
            .iter()
            .position(|pending| Some(pending.request_id) == request_id)?;
        Some(self.pending_sends.remove(index))
    }

    /// Removes and returns the failed first message queued under `request_id`.
    pub fn take_failed_send(&mut self, request_id: u64) -> Option<PendingSend> {
        let index = self
            .failed_sends
            .iter()
            .position(|failed| failed.request_id == request_id)?;
        Some(self.failed_sends.remove(index))
    }

    /// Whether a create event without a request ID may act on this window.
    fn accepts_uncorrelated_create(&self, request_id: Option<u64>) -> bool {
        request_id.is_none()
            && !self.multi_window_scoped
            && self.pending_create_request_id.is_none()
            && self.pending_sends.is_empty()
    }

    /// Applies a preference change in this window and queues it to be saved.
    ///
    /// A system prompt written in an open chat belongs to that chat, and so does every parameter
    /// in a chat with a preset from its folder. These are recorded on the chat instead, see
    /// [`Self::bind_edited_conversation`].
    pub fn change_preference(&mut self, change: PreferenceChange) {
        let is_chat_open = self.workspace_selection.is_some();
        let stays_in_chat = match &change {
            PreferenceChange::ShowTimestamps(_) => false,
            PreferenceChange::SystemPrompt(_) => is_chat_open,
            PreferenceChange::MaxTokens(_)
            | PreferenceChange::Temperature(_)
            | PreferenceChange::TopP(_) => is_chat_open && self.is_folder_preset_chat(),
        };
        let write_to = |params: &mut ModelParams| match &change {
            PreferenceChange::SystemPrompt(prompt) => params.system_prompt.clone_from(prompt),
            PreferenceChange::MaxTokens(limit) => params.max_tokens = *limit,
            PreferenceChange::Temperature(temperature) => params.temperature = *temperature,
            PreferenceChange::TopP(top_p) => params.top_p = *top_p,
            PreferenceChange::ShowTimestamps(_) => {}
        };
        match &change {
            PreferenceChange::ShowTimestamps(show) => self.show_timestamps = *show,
            PreferenceChange::SystemPrompt(prompt) => self.set_system_prompt(prompt.clone()),
            _ => {
                write_to(&mut self.model_params);
                self.selection_follows_conversation = false;
            }
        }
        if stays_in_chat {
            return;
        }
        // Written to the last saved values too: this is no choice of a model, so saving it must
        // not make this window's model the shared default.
        let default = self.workspace_selection.as_mut().map(|s| &mut s.params);
        let saved = [
            &mut self.saved_chat_settings,
            &mut self.default_chat_settings,
        ];
        for params in saved
            .into_iter()
            .flatten()
            .map(|settings| &mut settings.params)
            .chain(default)
        {
            write_to(params);
        }
        let setting = std::mem::discriminant(&change);
        self.unconfirmed_preferences
            .retain(|pending| std::mem::discriminant(&pending.change) != setting);
        self.unconfirmed_preferences.push(UnconfirmedPreference {
            change,
            progress: PreferenceSaveProgress::Waiting,
            changed_at: std::time::Instant::now(),
        });
    }

    /// Drops unsaved edits of the parameters that a preset has just replaced.
    pub(crate) fn forget_unsaved_param_edits(&mut self) {
        self.unconfirmed_preferences
            .retain(|pending| matches!(pending.change, PreferenceChange::ShowTimestamps(_)));
    }

    /// Returns the preference changes to send now and marks them as sent. Includes changes
    /// that could not be saved before, so that they are saved with the next one that can.
    pub fn take_unsent_preference_changes(&mut self) -> Vec<PreferenceChange> {
        self.unconfirmed_preferences
            .iter_mut()
            .filter(|pending| pending.progress != PreferenceSaveProgress::Sent)
            .map(|pending| {
                pending.progress = PreferenceSaveProgress::Sent;
                pending.change.clone()
            })
            .collect()
    }

    /// Stores a new or edited preset. An edit of the preset for new chats takes effect at once.
    /// An open chat keeps the parameters it has. The preset's hotkey slot is taken from any other
    /// preset, as the engine does on save.
    pub fn store_preset(&mut self, preset: AssistantPreset) {
        if let Some(slot) = preset.hotkey_slot {
            for other in &mut self.presets {
                if other.id != preset.id && other.hotkey_slot == Some(slot) {
                    other.hotkey_slot = None;
                }
            }
        }
        let Some(stored) = self.presets.iter_mut().find(|p| p.id == preset.id) else {
            self.presets.push(preset);
            return;
        };
        let previous = std::mem::replace(stored, preset.clone());
        self.with_default_selection(|state| {
            if state.active_preset_id == Some(preset.id) {
                state.reapply_edited_preset(&previous, &preset);
            }
        });
        self.sync_quick_ask_model();
    }

    /// Removes a preset. If new chats used it, they use none afterwards, and its prompt and
    /// parameters are no longer sent. A notice tells the user when that also ends a limit on MCP
    /// servers. An open chat keeps the prompt of the preset, and the engine keeps its limit.
    pub fn remove_preset(&mut self, preset_id: PresetId) {
        let Some(index) = self.presets.iter().position(|p| p.id == preset_id) else {
            return;
        };
        let removed = self.presets.remove(index);
        let was_default = self.with_default_selection(|state| {
            let was_default = state.active_preset_id == Some(preset_id);
            if was_default {
                state.active_preset_id = None;
                state.replace_preset_params(&removed.applied_params(), &ModelParams::default());
            }
            was_default
        });
        if was_default && !removed.enabled_mcp_servers.is_empty() {
            self.push_notification(
                NotificationLevel::Warning,
                "MCP server limit ended",
                format!(
                    "The deleted preset \"{}\" limited which MCP servers chats could use. New chats can now use every enabled server. To limit them again, select a preset with bound servers.",
                    removed.name
                ),
            );
        }
        self.refresh_conversation_selection();
        self.sync_quick_ask_model();
    }

    /// Moves the live model and parameters from one version of the active preset to the next.
    /// Values the user changed since selecting the preset stay as they are.
    fn reapply_edited_preset(&mut self, previous: &AssistantPreset, edited: &AssistantPreset) {
        let live = self.active_selection();
        let model_edited = previous.default_provider != edited.default_provider
            || previous.default_model != edited.default_model
            || previous.default_instance != edited.default_instance;
        let model_overridden = live.model_was_picked
            || live.scanned_url.is_some()
            || previous
                .default_provider
                .is_some_and(|provider| provider != live.provider)
            || previous
                .default_model
                .as_ref()
                .is_some_and(|model| *model != live.model_id);
        if model_edited && !model_overridden {
            let params = live.params.clone();
            let mut selection = self.with_preset(live, edited);
            selection.params = params;
            self.put_selection(selection);
        }
        let (before, after) = (previous.applied_params(), edited.applied_params());
        if !model_overridden && self.model_params.local_only == before.local_only {
            self.model_params.local_only = after.local_only;
        }
        self.replace_preset_params(&before, &after);
    }

    /// Replaces each live parameter that still has its value from `previous` with `next`.
    /// [`ModelParams::local_only`] is a promise and not a value that a preset can take back.
    fn replace_preset_params(&mut self, previous: &ModelParams, next: &ModelParams) {
        let live = &mut self.model_params;
        if live.temperature == previous.temperature {
            live.temperature = next.temperature;
        }
        if live.top_p == previous.top_p {
            live.top_p = next.top_p;
        }
        if live.max_tokens == previous.max_tokens {
            live.max_tokens = next.max_tokens;
        }
        if live.reasoning_effort == previous.reasoning_effort {
            live.reasoning_effort = next.reasoning_effort;
        }
        if live.tools_enabled == previous.tools_enabled {
            live.tools_enabled = next.tools_enabled;
        }
        let trimmed = |prompt: &Option<String>| prompt.as_deref().unwrap_or("").trim().to_owned();
        if trimmed(&live.system_prompt) == trimmed(&previous.system_prompt) {
            live.system_prompt.clone_from(&next.system_prompt);
        }
        // An edit that is still waiting to be saved is void once the preset replaced it.
        let live = AppPreferences {
            show_timestamps: self.show_timestamps,
            model_params: self.model_params.clone(),
            ..AppPreferences::default()
        };
        self.unconfirmed_preferences
            .retain(|pending| pending.change.is_applied_in(&live));
    }

    /// Takes over the stored presets, including edits and deletions made in another window.
    /// Returns whether the preferences must be saved, because the provider of the default was
    /// corrected.
    fn replace_presets(
        &mut self,
        presets: Vec<AssistantPreset>,
        active_preset_id: Option<PresetId>,
    ) -> bool {
        // The first list only replaces the built-in presets. After that, a change comes from the
        // preset editor of another window.
        let first = !std::mem::replace(&mut self.presets_loaded, true);
        self.submitted_presets.retain(|p| !presets.contains(p));
        // The event carries the default for new windows, not the preset of an open chat.
        let previous_id = self.default_selection().preset_id;
        let persist = self.without_choice(|state| {
            if !first {
                state.with_default_selection(|state| state.note_stored_presets(&presets));
                let previous = previous_id.and_then(|id| state.preset(id)).cloned();
                if let Some(previous) = previous {
                    match presets.iter().find(|p| p.id == previous.id) {
                        Some(stored) if *stored != previous => {
                            state.with_default_selection(|state| {
                                state.reapply_edited_preset(&previous, stored);
                            });
                        }
                        Some(_) => {}
                        None => state.remove_preset(previous.id),
                    }
                }
            }
            state.presets = presets;
            state.with_default_selection(|state| {
                if (first || !state.multi_window_scoped)
                    && state.active_preset_id != active_preset_id
                {
                    if std::mem::take(&mut state.local_promise_was_adopted) {
                        state.model_params.local_only = false;
                    }
                    state.forget_choices_of_previous_preset(active_preset_id);
                    state.active_preset_id = active_preset_id;
                }
                state.repair_active_provider_id()
            })
        });
        self.without_choice(Self::adopt_local_promise_of_default);
        self.refresh_conversation_selection();
        self.sync_active_model();
        self.sync_default_arena_slots();
        persist
    }

    /// Returns `true` when a Quick Ask event answers the request this window is waiting on.
    ///
    /// Quick Ask events reach every window and request ids repeat across windows, so the
    /// window id must match too.
    fn owns_quick_ask_request(&self, window_id: WindowId, request_id: u64) -> bool {
        window_id == self.window_id && self.quick_ask.active_request_id == Some(request_id)
    }

    /// Like [`Self::owns_quick_ask_request`], for the request that this window stopped last.
    fn stopped_quick_ask_request(&self, window_id: WindowId, request_id: u64) -> bool {
        window_id == self.window_id && self.quick_ask.stopped_request_id == Some(request_id)
    }

    /// Enters Edit & Branch mode for `target_id`, staging its attachments and setting the
    /// unsent draft (`current_text` plus the staged attachments) aside.
    ///
    /// Returns the text to load into the composer, or `None` when the active conversation has
    /// no such message. Switching targets while already editing keeps the original draft
    /// stashed, because the composer then holds edit text rather than a draft.
    #[must_use]
    pub fn begin_message_edit(
        &mut self,
        target_id: MessageId,
        current_text: &str,
    ) -> Option<String> {
        let target = self.active_tree.as_ref()?.get(target_id)?;
        let content = self.composer_text_for_edit(target);
        let target_attachments = target.attachments.clone();
        let previous_attachments =
            std::mem::replace(&mut self.composer_attachments, target_attachments);
        let previous_url_fetches = std::mem::take(&mut self.pending_url_fetches);
        let previous_image_conversions = std::mem::take(&mut self.pending_image_conversions);
        let previous_mcp_requests = std::mem::take(&mut self.pending_mcp_requests);
        // The edit itself uses the window's model.
        let previous_model = self.composer_draft_model.take();
        if self.editing_message_id.replace(target_id).is_none() {
            self.stashed_composer_draft = Some(ComposerDraft {
                text: current_text.to_owned(),
                attachments: previous_attachments,
                model: previous_model,
                pending_url_fetches: previous_url_fetches,
                pending_mcp_requests: previous_mcp_requests,
                pending_image_conversions: previous_image_conversions,
            });
        }
        self.reset_composer_transients();
        Some(content)
    }

    /// Leaves Edit & Branch mode and puts the stashed attachments back in the composer.
    ///
    /// Pages and MCP replies still loading and images still converting for the edit are forgotten,
    /// so they cannot land in the draft later.
    ///
    /// Returns the stashed text to load into the composer, or `None` when no edit was active.
    #[must_use]
    pub fn end_message_edit(&mut self) -> Option<String> {
        self.editing_message_id.take()?;
        let draft = self.stashed_composer_draft.take().unwrap_or_default();
        self.composer_attachments = draft.attachments;
        self.pending_url_fetches = draft.pending_url_fetches;
        self.pending_image_conversions = draft.pending_image_conversions;
        self.pending_mcp_requests = draft.pending_mcp_requests;
        self.composer_draft_model = draft.model;
        self.reset_composer_transients();
        Some(draft.text)
    }

    /// Marks the conversion of pasted image `id` as finished and returns the attachments of the
    /// draft it was pasted into, which Edit & Branch may have set aside in the meantime.
    ///
    /// Returns `None` when the window no longer holds that draft: the chat has changed, or it
    /// was an edit that has since been cancelled or replaced by another one.
    pub(crate) fn finish_image_conversion(
        &mut self,
        id: AttachmentId,
    ) -> Option<&mut Vec<Attachment>> {
        let current = (
            &mut self.pending_image_conversions,
            &mut self.composer_attachments,
        );
        let stashed = self
            .stashed_composer_draft
            .as_mut()
            .map(|draft| (&mut draft.pending_image_conversions, &mut draft.attachments));
        for (pending, attachments) in stashed.into_iter().chain([current]) {
            if let Some(index) = pending.iter().position(|pending_id| *pending_id == id) {
                pending.remove(index);
                return Some(attachments);
            }
        }
        None
    }

    /// The draft that Edit & Branch mode has set aside, as text and attachments. `None` when no
    /// edit is active, so the composer itself holds the draft.
    pub(crate) fn stashed_draft(&self) -> Option<(&str, &[Attachment])> {
        self.stashed_composer_draft
            .as_ref()
            .map(|draft| (draft.text.as_str(), &draft.attachments[..]))
    }

    /// The files of the unsent draft, which Edit & Branch mode may have set aside.
    pub(crate) fn draft_attachments_mut(&mut self) -> &mut Vec<Attachment> {
        match &mut self.stashed_composer_draft {
            Some(draft) => &mut draft.attachments,
            None => &mut self.composer_attachments,
        }
    }

    /// `@url` pages still loading for the unsent draft, not for an edit.
    pub(crate) fn draft_url_fetches(&self) -> &[String] {
        self.stashed_composer_draft
            .as_ref()
            .map_or(&self.pending_url_fetches, |draft| {
                &draft.pending_url_fetches
            })
    }

    /// Adds an older `draft` above the one that Edit & Branch mode has set aside. Returns `false`
    /// when no edit is active.
    pub(crate) fn put_before_stashed_draft(&mut self, draft: &UnsentDraft) -> bool {
        let Some(stashed) = self.stashed_composer_draft.as_mut() else {
            return false;
        };
        let joined = draft.clone().followed_by(UnsentDraft {
            text: std::mem::take(&mut stashed.text),
            attachments: std::mem::take(&mut stashed.attachments),
        });
        stashed.text = joined.text;
        stashed.attachments = joined.attachments;
        true
    }

    /// Closes composer menus, previews, and confirmations that refer to replaced contents.
    pub(crate) fn reset_composer_transients(&mut self) {
        self.slash_menu_open = false;
        self.slash_menu_selected = 0;
        self.slash_menu_navigated = false;
        self.mention_menu_open = false;
        self.mention_trigger = None;
        self.mention_selected = 0;
        self.knowledge_preview_hits.clear();
        self.preview_attachment_id = None;
        self.pending_over_budget_confirm = false;
        self.pending_text_only_images_confirm = false;
    }

    /// Looks up the theme named by [`Self::active_theme_name`] among the built-in and then the
    /// imported themes. Returns `None` while an imported theme is not loaded (or unreadable).
    #[must_use]
    pub fn active_theme(&self) -> Option<ShaleThemeTokens> {
        crate::theme::builtin_theme_by_name(&self.active_theme_name).or_else(|| {
            self.custom_themes
                .iter()
                .find(|theme| theme.name == self.active_theme_name)
                .cloned()
        })
    }

    /// Returns [`Self::active_theme`], or Shale Dark or Shale Light when it is not available.
    #[must_use]
    pub fn effective_theme(&self) -> ShaleThemeTokens {
        self.active_theme().unwrap_or_else(|| {
            if self.is_dark {
                crate::theme::shale_dark_tokens()
            } else {
                crate::theme::shale_light_tokens()
            }
        })
    }

    /// Replaces what discovery once found on a local server with its newest model list, so
    /// that the model picker loses deleted models and the card counts new ones.
    fn update_discovered_models(&mut self, provider_id: ProviderId, models: &[ModelInfo]) {
        let Some(config) = self.providers.iter().find(|c| c.id == provider_id) else {
            return;
        };
        if !config.kind.is_local() {
            return;
        }
        for runtime in &mut self.discovered_runtimes {
            if runtime.kind == config.kind
                && server_address(&runtime.base_url) == server_address(&config.base_url)
            {
                runtime.models = models.to_vec();
            }
        }
    }

    /// Gives an open delete dialog the newest size and use of its model, or closes it if the
    /// model is no longer installed.
    fn update_pending_model_delete(
        &mut self,
        provider_id: ProviderId,
        installed: &[InstalledLocalModel],
    ) {
        if let Some(PendingDelete {
            target:
                DeleteTarget::LocalModel {
                    provider_id: id,
                    model,
                    ..
                },
            ..
        }) = &mut self.pending_delete
            && *id == provider_id
        {
            match installed.iter().find(|entry| entry.name == model.name) {
                Some(newest) => *model = newest.clone(),
                None => self.pending_delete = None,
            }
        }
    }

    /// Closes an open delete dialog if its provider was removed or got another address, for
    /// example in another window. The question was about the old server.
    fn close_outdated_model_delete(&mut self) {
        if let Some(PendingDelete {
            target:
                DeleteTarget::LocalModel {
                    provider_id,
                    base_url,
                    ..
                },
            ..
        }) = &self.pending_delete
            && !self.providers.iter().any(|config| {
                config.id == *provider_id && config.effective_base_url() == base_url.as_str()
            })
        {
            self.pending_delete = None;
        }
    }

    /// Applies an incoming [`CoreEvent`] from the background engine.
    pub fn apply_core_event(&mut self, event: CoreEvent) -> CoreEventEffect {
        let mut effect = CoreEventEffect::default();
        // `Notification` is nothing but a toast and has its own arm below.
        let notice = match &event {
            // `push_reply_error` shows this one, with a link to the conversation.
            CoreEvent::Notification { .. } | CoreEvent::StreamError { .. } => None,
            _ if self.notices_shown_by_app => None,
            other => other.notice(),
        };
        if let Some(notice) = notice
            && match notice.scope {
                NoticeScope::App => true,
                NoticeScope::Window(id) => id == self.window_id,
                NoticeScope::Conversation(id) => self.active_conversation_id() == Some(id),
            }
        {
            self.push_notification(notice.level, notice.title, notice.message);
        }
        match event {
            CoreEvent::ConversationsLoaded {
                conversations,
                folders,
            } => {
                if conversations.is_empty() {
                    self.accept_initial_conversation = false;
                }
                self.conversations = conversations;
                self.conversations_loaded = true;
                self.folders = folders;
                self.bump_sidebar_generation();
            }
            CoreEvent::ConversationLoaded { mut tree } => {
                self.keep_unconfirmed_selection(tree.conversation_mut());
                let loaded_id = tree.conversation().id;
                self.track_loaded_tree(&tree);
                if self.multi_window_scoped {
                    let active_matches = self
                        .active_tree
                        .as_ref()
                        .is_some_and(|t| t.conversation().id == loaded_id);
                    let explicitly_requested = self.pending_conversation_id == Some(loaded_id)
                        || (self.accept_initial_conversation
                            && self.active_tree.is_none()
                            && self.pending_create_request_id.is_none()
                            && self.pending_sends.is_empty());
                    if !active_matches && !explicitly_requested {
                        return effect;
                    }
                }
                // Keep `pending_sends` on a generic `ConversationLoaded`. Only the matching
                // `ConversationCreated` or `ConversationCreateFailed` answers one.
                self.apply_loaded_conversation_tree(*tree, false, &mut effect);
            }
            CoreEvent::ConversationCreated { request_id, tree } => {
                let accepts_uncorrelated = self.accepts_uncorrelated_create(request_id);
                let is_current_create =
                    request_id.is_some() && self.pending_create_request_id == request_id;
                let loaded_id = tree.conversation().id;
                let pending = self.take_pending_send(request_id);
                // Folder choices made in a blank chat belong to the conversation created for
                // it. If the user has opened another chat since, they come with the message.
                let choices =
                    if (is_current_create || accepts_uncorrelated) && self.active_tree.is_none() {
                        std::mem::take(&mut self.draft_knowledge_overrides)
                    } else {
                        pending
                            .as_ref()
                            .map(|p| p.knowledge_overrides.clone())
                            .unwrap_or_default()
                    };
                if !choices.is_empty() {
                    self.conversation_knowledge_overrides
                        .insert(loaded_id, choices.clone());
                    effect.persist_knowledge_overrides = Some((loaded_id, choices));
                }
                if is_current_create {
                    self.pending_create_request_id = None;
                }
                // A superseded create still delivers its message, but leaves the window on
                // whatever the user opened since.
                if is_current_create || accepts_uncorrelated {
                    self.apply_loaded_conversation_tree(*tree, is_current_create, &mut effect);
                }
            }
            CoreEvent::ConversationCreateFailed { request_id, error } => {
                let accepts_uncorrelated = self.accepts_uncorrelated_create(request_id);
                let is_current_create =
                    request_id.is_some() && self.pending_create_request_id == request_id;
                let failed_send = self.take_pending_send(request_id);
                if failed_send.is_none() && !is_current_create && !accepts_uncorrelated {
                    return effect;
                }
                if is_current_create {
                    self.pending_create_request_id = None;
                }
                if let Some(failed) = failed_send {
                    // Only offer the draft to the composer while the window is still on the blank
                    // chat it was sent from. Anywhere else it could be sent to the wrong chat.
                    if is_current_create
                        && self.active_tree.is_none()
                        && self.pending_conversation_id.is_none()
                        && self.composer_attachments.is_empty()
                    {
                        effect.restore_failed_send = Some(failed.request_id);
                    }
                    self.failed_sends.push(failed);
                }
                self.push_notification(NotificationLevel::Error, "Create Failed", error);
            }
            CoreEvent::ConversationLoadFailed {
                conversation_id, ..
            } => {
                // Stop waiting, so a later lag resync refreshes the chat on screen again.
                if self.pending_conversation_id == Some(conversation_id) {
                    self.pending_conversation_id = None;
                }
            }
            // The root view owns the composer and handles these.
            CoreEvent::ComposerDraftLoaded { .. }
            | CoreEvent::SendRejected { .. }
            | CoreEvent::EditRejected { .. }
            | CoreEvent::QuickAskPromotionFailed { .. } => {}
            CoreEvent::ConversationUpdated { mut conversation } => {
                self.keep_unconfirmed_selection(&mut conversation);
                let mut leaf_changed = false;
                let is_active = self.active_conversation_id() == Some(conversation.id);
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation.id
                {
                    leaf_changed = tree.conversation().active_leaf != conversation.active_leaf;
                    // The chat was moved, or a preset was picked for it in another window.
                    if tree.conversation().preset_over_workspace()
                        != conversation.preset_over_workspace()
                    {
                        self.selection_follows_conversation = true;
                    }
                    tree.set_conversation(conversation.clone());
                }
                if leaf_changed {
                    self.rebuild_active_path_cache();
                    self.refresh_in_chat_find_matches();
                    self.reconcile_artifact_pane_for_active_branch();
                    effect.reset_scroller = Some(self.active_message_count());
                }
                let mut needs_sort = false;
                let mut sidebar_changed = false;
                if let Some(summary) = self
                    .conversations
                    .iter_mut()
                    .find(|c| c.id == conversation.id)
                {
                    needs_sort = summary.pinned != conversation.pinned
                        || summary.updated_at != conversation.updated_at;
                    sidebar_changed = needs_sort
                        || summary.title != conversation.title
                        || summary.folder_id != conversation.folder_id;
                    summary.title = conversation.title;
                    summary.folder_id = conversation.folder_id;
                    summary.pinned = conversation.pinned;
                    summary.preset_id = conversation.preset_id;
                    summary.updated_at = conversation.updated_at;
                }
                if needs_sort {
                    sort_conversation_summaries(&mut self.conversations);
                }
                if sidebar_changed {
                    self.bump_sidebar_generation();
                }
                if is_active {
                    // Another window may have changed this chat's selection.
                    let previous_params = self.model_params.clone();
                    self.refresh_conversation_selection();
                    effect.sync_model_params = self.model_params != previous_params;
                }
            }
            CoreEvent::ConversationSelectionNotSaved {
                conversation_id,
                preset_id,
                model,
                params,
            } => {
                self.forget_unsaved_selection(conversation_id, preset_id, &model, &params);
            }
            CoreEvent::ConversationSummaryUpdated { summary } => {
                if let Some(existing) = self.conversations.iter_mut().find(|c| c.id == summary.id) {
                    *existing = summary;
                } else {
                    self.conversations.push(summary);
                }
                sort_conversation_summaries(&mut self.conversations);
                self.bump_sidebar_generation();
            }
            // Handled by the root view, which owns the text of the dialog.
            CoreEvent::FolderSaveFinished { .. } => {}
            CoreEvent::ConversationDeleted { conversation_id } => {
                // The note has nothing left to belong to, so it is not saved.
                if self.rating_note_editor.is_some_and(|editor| {
                    matches!(editor.reply, RatedReply::Message { conversation_id: rated, .. }
                        if rated == conversation_id)
                }) {
                    self.rating_note_editor = None;
                }
                self.prune_conversation_citations(conversation_id);
                // Another window may delete the thread while this one still asks about it.
                if matches!(
                    &self.pending_delete,
                    Some(PendingDelete {
                        target: DeleteTarget::Conversation { conversation_id: id, .. },
                        ..
                    }) if *id == conversation_id
                ) {
                    self.pending_delete = None;
                }
                self.conversation_knowledge_overrides
                    .remove(&conversation_id);
                self.deleting_messages
                    .retain(|(id, _)| *id != conversation_id);
                self.forget_conversation_activity(conversation_id);
                self.conversations.retain(|c| c.id != conversation_id);
                if self
                    .arena_branch_point
                    .as_ref()
                    .is_some_and(|point| point.conversation_id == conversation_id)
                {
                    self.change_arena_branch_point(None);
                }
                if let Some(session) = &mut self.arena_session
                    && session
                        .context
                        .is_some_and(|context| context.conversation_id == conversation_id)
                {
                    // The answers can still be continued, but only as a new conversation.
                    session.context = None;
                }
                effect.repeat_global_search = self.drop_search_hits_of(conversation_id);
                self.bump_sidebar_generation();
                if self.pending_conversation_id == Some(conversation_id) {
                    self.pending_conversation_id = None;
                }
                if self.compacting_conversation_id == Some(conversation_id) {
                    self.compacting_conversation_id = None;
                }
                if self
                    .active_tree
                    .as_ref()
                    .is_some_and(|t| t.conversation().id == conversation_id)
                {
                    self.active_tree = None;
                    effect.restore_composer_text = self.end_message_edit();
                    self.invalidate_message_text_cache();
                    self.rebuild_active_path_cache();
                    self.refresh_in_chat_find_matches();
                    self.artifact_pane.reset_for_conversation_change();
                    self.clear_per_conversation_ephemeral_state();
                    self.in_chat_find_matches.clear();
                    self.in_chat_find_matches.shrink_to_fit();
                    self.in_chat_find_matches_by_message.clear();
                    self.in_chat_find_matches_by_message.shrink_to_fit();
                    self.in_chat_find_matched_rows.clear();
                    self.in_chat_find_matched_rows.shrink_to_fit();
                    self.in_chat_find_current = 0;
                    effect.conversation_changed = true;
                    effect.reset_scroller = Some(0);
                }
                if self.active_tree.is_none() && self.workspace_selection.is_some() {
                    self.restore_workspace_selection();
                    effect.sync_model_params = true;
                }
                self.sync_compaction_in_progress();
            }
            CoreEvent::ConversationBranchesCounted {
                conversation_id,
                branch_count: counted,
            } => {
                if let Some(PendingDelete {
                    target:
                        DeleteTarget::Conversation {
                            conversation_id: id,
                            branch_count,
                            ..
                        },
                    ..
                }) = &mut self.pending_delete
                    && *id == conversation_id
                {
                    *branch_count = Some(counted);
                }
            }
            CoreEvent::MessageDeletePending {
                conversation_id,
                message_id,
            } => {
                self.deleting_messages.insert((conversation_id, message_id));
            }
            CoreEvent::MessageDeleted {
                conversation_id,
                message_id,
                active_leaf,
            } => {
                self.deleting_messages
                    .remove(&(conversation_id, message_id));
                effect.repeat_global_search = self.drop_search_hits_of(conversation_id);
                let removed = self
                    .active_tree
                    .as_mut()
                    .filter(|tree| tree.conversation().id == conversation_id)
                    .and_then(|tree| {
                        let removed = tree.remove_subtree(message_id).ok()?;
                        // The engine may remember a different branch below the fallback
                        // sibling, and its choice is the one that was persisted.
                        let mut conversation = tree.conversation().clone();
                        conversation.active_leaf = active_leaf;
                        tree.set_conversation(conversation);
                        Some(removed)
                    });
                if let Some(removed) = removed {
                    let removed: HashSet<MessageId> = removed.into_iter().collect();
                    for &id in &removed {
                        self.remove_message_citation(id);
                        self.expanded_reasoning.remove(&id);
                        self.unsaved_reply_ids.remove(&id);
                    }
                    self.message_citation_order
                        .retain(|id| !removed.contains(id));
                    if matches!(
                        self.rating_note_editor,
                        Some(RatingNoteEditor {
                            reply: RatedReply::Message { message_id, .. },
                            ..
                        }) if removed.contains(&message_id)
                    ) {
                        self.rating_note_editor = None;
                    }
                    if self
                        .editing_message_id
                        .is_some_and(|id| removed.contains(&id))
                    {
                        // The draft that the edit replaced comes back into the composer.
                        effect.restore_composer_text = self.end_message_edit();
                    }
                    for slot in [
                        &mut self.copied_message_id,
                        &mut self.copied_plain_message_id,
                        &mut self.highlighted_message_id,
                        &mut self.pending_delete_message_id,
                    ] {
                        if slot.is_some_and(|id| removed.contains(&id)) {
                            *slot = None;
                        }
                    }
                    self.invalidate_message_text_cache();
                    self.rebuild_active_path_cache();
                    self.reconcile_artifact_pane_for_active_branch();
                    if self.in_chat_find_open {
                        self.recompute_in_chat_find_matches();
                    }
                    effect.reset_scroller = Some(self.active_message_count());
                    effect.scroll_to_end = true;
                }
            }
            CoreEvent::MessageDeleteFailed {
                conversation_id,
                message_id,
            } => {
                self.deleting_messages
                    .remove(&(conversation_id, message_id));
            }
            CoreEvent::MessageAdded {
                conversation_id,
                message,
            } => {
                let mut added_to_active = false;
                let streaming_reply_id = (message.role == Role::Assistant
                    && message.status.is_in_progress())
                .then_some(message.id);
                if let Some(message_id) = streaming_reply_id {
                    self.activity.reply_running(conversation_id, message_id);
                }
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    let _ = tree.insert_message(*message);
                    added_to_active = true;
                }
                if added_to_active {
                    self.rebuild_active_path_cache();
                    self.refresh_in_chat_find_matches();
                    effect.reset_scroller = Some(self.active_message_count());
                    effect.scroll_to_end = true;
                    if let Some(message_id) = streaming_reply_id {
                        self.announce_reply_started(message_id);
                    }
                }
                self.count_added_message(conversation_id);
            }
            CoreEvent::InactiveMessageAdded {
                conversation_id,
                message,
            } => {
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    let parent_id = message.parent_id;
                    // `insert_message` opens the new message, so the open branch is put back.
                    let open_leaf = tree.conversation().active_leaf;
                    let _ = tree.insert_message(*message);
                    tree.conversation_mut().active_leaf = open_leaf;
                    self.rebuild_active_path_cache();
                    // A visible sibling of the new message may gain its branch switcher.
                    let sibling_row = match parent_id {
                        Some(parent_id) => self.active_row_index(parent_id).map(|row| row + 1),
                        None => Some(0),
                    };
                    if let Some(row) = sibling_row.filter(|row| *row < self.active_message_count())
                    {
                        effect.push_remeasure_row(row);
                    }
                }
                self.count_added_message(conversation_id);
            }
            CoreEvent::StreamDelta {
                conversation_id,
                message_id,
                text_delta,
                reasoning_delta,
            } => {
                self.activity.reply_running(conversation_id, message_id);
                if self.active_conversation_id() == Some(conversation_id) {
                    let delta_tokens = estimate_tokens(&text_delta).max(1) as f32;
                    let sample = (delta_tokens * 22.0).clamp(18.0, 140.0);
                    self.push_token_rate_sample(sample);

                    // Resolve the row first: this refreshes a stale cache from the message
                    // as it was before the delta, so the delta is never counted twice.
                    let row_ix = self.active_row_index(message_id);
                    if let Some(msg) = self
                        .active_tree
                        .as_mut()
                        .and_then(|tree| tree.get_mut(message_id))
                    {
                        if row_ix.is_some() {
                            self.active_path_cache.get_mut().append_stream_delta(
                                msg,
                                &text_delta,
                                reasoning_delta.as_deref(),
                            );
                        } else {
                            append_delta_text(msg, &text_delta, reasoning_delta.as_deref());
                        }
                    }
                    self.announce_reply_started(message_id);
                    // Also for replies on another branch, whose cached text would otherwise be
                    // stale when the user navigates back.
                    if !text_delta.is_empty() {
                        self.mark_message_text_dirty(message_id);
                    }
                    if reasoning_delta.is_some() {
                        self.reasoning_text_cache.get_mut().mark_dirty(message_id);
                    }
                    let cache = self.active_path_cache.get_mut();
                    if cache.generating_message_id != Some(message_id)
                        && let Some(tree) = self.active_tree.as_ref()
                        && tree.get(message_id).is_some()
                    {
                        cache.track_generating_message(tree, message_id);
                    }
                    if let Some(ix) = row_ix {
                        self.extend_in_chat_find_matches(
                            ix,
                            message_id,
                            reasoning_delta.map_or(0, |delta| delta.len()),
                            text_delta.len(),
                        );
                        effect.remeasure_row = Some(ix);
                    }
                }
            }
            CoreEvent::StreamTextWasReasoning {
                conversation_id,
                message_id,
                content_start,
            } => {
                if self.active_conversation_id() == Some(conversation_id) {
                    let row_ix = self.active_row_index(message_id);
                    if let Some(msg) = self
                        .active_tree
                        .as_mut()
                        .and_then(|tree| tree.get_mut(message_id))
                    {
                        let before = estimate_message_tokens(msg);
                        move_text_to_reasoning(&mut msg.content, &mut msg.reasoning, content_start);
                        if row_ix.is_some() {
                            // The next delta notices the new lengths and rescans.
                            self.active_path_cache
                                .get_mut()
                                .replace_history_tokens(before, estimate_message_tokens(msg));
                        }
                    }
                    self.mark_message_text_dirty(message_id);
                    // Matches in the moved text now point to the wrong place.
                    self.refresh_in_chat_find_matches();
                    effect.remeasure_row = row_ix;
                }
            }
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                usage,
                latency,
                pricing,
                status,
            } => {
                self.announced_reply_ids.remove(&message_id);
                effect.activity = self.track_reply_ended(conversation_id, message_id, &status);
                if self.active_conversation_id() == Some(conversation_id)
                    && let Some(lat) = latency
                    && lat.tokens_per_sec.is_finite()
                    && lat.tokens_per_sec >= 0.5
                {
                    self.push_token_rate_sample(lat.tokens_per_sec as f32);
                }
                let mut matched_active = false;
                let mut token_delta: Option<(usize, usize)> = None;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    if let Some(msg) = tree.get_mut(message_id) {
                        let before = estimate_message_tokens(msg);
                        msg.usage = usage;
                        msg.latency = latency;
                        msg.pricing = pricing;
                        msg.status = status;
                        let after = estimate_message_tokens(msg);
                        token_delta = Some((before, after));
                    }
                    matched_active = true;
                }
                if matched_active {
                    self.mark_message_text_dirty(message_id);
                    self.announce_reply_finished(message_id);
                    if let Some(tree) = self.active_tree.as_ref() {
                        let (active_usage, active_cost_usd) = tree.active_path_usage_and_cost();
                        let active_unknown_costs = tree.active_path_unknown_costs();
                        let cache = self.active_path_cache.get_mut();
                        cache.active_usage = active_usage;
                        cache.active_cost_usd = active_cost_usd;
                        cache.active_unknown_costs = active_unknown_costs;
                    }
                    self.invalidate_branch_map_cache();
                    if let Some(ix) = self.active_row_index(message_id) {
                        if let Some((before, after)) = token_delta {
                            let cache = self.active_path_cache.get_mut();
                            cache.history_tokens = cache
                                .history_tokens
                                .saturating_sub(before)
                                .saturating_add(after);
                        }
                        effect.remeasure_row = Some(ix);
                    }
                    self.follow_joined_artifact();
                }
            }
            CoreEvent::ReplySaveStateChanged {
                conversation_id: _,
                message_id,
                saved,
            } => {
                let changed = if saved {
                    self.unsaved_reply_ids.remove(&message_id)
                } else {
                    self.unsaved_reply_ids.insert(message_id)
                };
                if changed {
                    effect.remeasure_row = self.active_row_index(message_id);
                }
            }
            CoreEvent::StreamError {
                conversation_id,
                message_id,
                error,
                usage,
            } => {
                self.announced_reply_ids.remove(&message_id);
                effect.activity = self.track_reply_ended(
                    conversation_id,
                    message_id,
                    &MessageStatus::Error(error.clone()),
                );
                let mut matched_active = false;
                let mut token_delta: Option<(usize, usize)> = None;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    if let Some(msg) = tree.get_mut(message_id) {
                        let before = estimate_message_tokens(msg);
                        msg.status = MessageStatus::Error(error.clone());
                        msg.usage = usage;
                        let after = estimate_message_tokens(msg);
                        token_delta = Some((before, after));
                    }
                    matched_active = true;
                }
                if matched_active {
                    self.mark_message_text_dirty(message_id);
                    if let Some(tree) = self.active_tree.as_ref() {
                        let (active_usage, active_cost_usd) = tree.active_path_usage_and_cost();
                        let active_unknown_costs = tree.active_path_unknown_costs();
                        let cache = self.active_path_cache.get_mut();
                        cache.active_usage = active_usage;
                        cache.active_cost_usd = active_cost_usd;
                        cache.active_unknown_costs = active_unknown_costs;
                    }
                    self.invalidate_branch_map_cache();
                    if let Some(ix) = self.active_row_index(message_id) {
                        if let Some((before, after)) = token_delta {
                            let cache = self.active_path_cache.get_mut();
                            cache.history_tokens = cache
                                .history_tokens
                                .saturating_sub(before)
                                .saturating_add(after);
                        }
                        effect.remeasure_row = Some(ix);
                    }
                    self.follow_joined_artifact();
                }
                if !self.notices_shown_by_app {
                    self.push_reply_error(conversation_id, error);
                }
            }
            CoreEvent::ArenaPromptReturned { window_id, prompt } => {
                if window_id == self.window_id {
                    effect.returned_arena_prompt = Some(prompt);
                }
            }
            CoreEvent::MessageAttachmentAdded {
                conversation_id,
                message_id,
                attachment,
            } => {
                // Generated pictures are not sent again, so the estimates stay as they are.
                let mut is_new = false;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                    && let Some(msg) = tree.get_mut(message_id)
                    && !msg.attachments.iter().any(|att| att.id == attachment.id)
                {
                    msg.attachments.push(*attachment);
                    is_new = true;
                }
                if is_new && let Some(ix) = self.active_row_index(message_id) {
                    effect.remeasure_row = Some(ix);
                }
            }
            CoreEvent::ArenaLeavesDevice {
                window_id,
                request,
                columns,
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                // An answer to an earlier request must not bring up a later one.
                let is_own = |command: &mut AppCommand| match (&request, command) {
                    (
                        ArenaRequest::Run {
                            conversation_id,
                            prompt,
                        },
                        AppCommand::RunArenaFromConversation {
                            conversation_id: sent_from,
                            prompt: sent,
                            ..
                        },
                    ) => conversation_id == sent_from && prompt == sent,
                    (
                        ArenaRequest::Retry { session_id },
                        AppCommand::RetryArenaColumn {
                            session_id: sent_for,
                            column_index,
                            ..
                        },
                    ) => session_id == sent_for && columns == [*column_index],
                    _ => false,
                };
                if let Some(command) = self.submitted_arena_command.take_if(is_own) {
                    self.pending_arena_leave = Some(PendingArenaLeave {
                        command,
                        columns,
                        slots: self.arena_slots.clone(),
                    });
                }
            }
            CoreEvent::ArenaStarted { window_id, session } => {
                // Every window lists the run, so that it can be stopped from any of them, also
                // after its own window has closed.
                if let Some(rows) = &mut self.arena_history.sessions
                    && rows.iter().all(|row| row.id != session.id)
                {
                    rows.insert(0, ArenaSessionSummary::new(&session, true));
                }
                if window_id != self.window_id {
                    return effect;
                }
                self.submitted_arena_command.take_if(|sent| {
                    matches!(sent, AppCommand::RunArenaFromConversation { prompt, .. }
                        if *prompt == session.prompt)
                });
                if self.arena_slots.len() != session.columns.len()
                    || self
                        .arena_slots
                        .iter()
                        .zip(session.columns.iter())
                        .any(|(s, c)| {
                            s.provider_kind != c.provider_kind
                                || s.model_id != c.model_id
                                || (c.provider_id.is_some() && s.provider_id != c.provider_id)
                        })
                {
                    self.arena_slots = session
                        .columns
                        .iter()
                        .map(|col| ArenaTarget {
                            provider_id: col.provider_id.or_else(|| {
                                self.card_for_unnamed_model(col.provider_kind, &col.model_id)
                                    .map(|c| c.id)
                            }),
                            provider_kind: col.provider_kind,
                            model_id: col.model_id.clone(),
                            params: col.params.clone(),
                        })
                        .collect();
                    // This run was configured elsewhere, so keep the parameters it used.
                    self.pin_arena_params_from_session(&session);
                }
                self.announce_start(
                    AnnouncedAction::Arena(session.id),
                    format!("Arena started: {} models responding", session.columns.len()),
                );
                self.arena_session = Some(*session);
                self.arena_param_editor = None;
                self.arena_history.open = false;
                self.mark_seen(ActivitySource::Arena);
                // A late reply to an earlier request must not replace this run.
                self.arena_history.pending_reopen = None;
                self.invalidate_arena_text_cache();
                self.mode = AppMode::Arena;
            }
            CoreEvent::ArenaSessionsListed {
                window_id,
                sessions,
                has_more,
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                self.arena_history.sessions = Some(sessions);
                self.arena_history.has_more = has_more;
                self.arena_history.load_failed = false;
            }
            CoreEvent::ArenaSessionsListFailed { window_id } => {
                if window_id == self.window_id {
                    self.arena_history.load_failed = true;
                }
            }
            CoreEvent::ArenaSessionLoaded {
                window_id,
                session,
                context_message_count,
            } => {
                if window_id == self.window_id
                    && self.arena_history.pending_reopen == Some(session.id)
                    && !self.is_arena_streaming()
                {
                    self.reopen_arena_session(*session, context_message_count);
                }
            }
            CoreEvent::ArenaSessionDeleted { session_id } => {
                if let Some(sessions) = &mut self.arena_history.sessions {
                    sessions.retain(|s| s.id != session_id);
                }
                if self.arena_history.confirm_delete == Some(session_id) {
                    self.arena_history.confirm_delete = None;
                }
                if self
                    .arena_session
                    .as_ref()
                    .is_some_and(|s| s.id == session_id)
                {
                    // Keep the columns ready for another run, but stop showing deleted output.
                    self.arena_slots = self.resolved_arena_targets();
                    self.arena_slots_customized = true;
                    self.arena_session = None;
                    self.invalidate_arena_text_cache();
                }
            }
            CoreEvent::ArenaDelta {
                session_id,
                column_index,
                text_delta,
                reasoning_delta,
            } => {
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                {
                    let text_changed = !text_delta.is_empty();
                    let _ =
                        session.append_delta(column_index, &text_delta, reasoning_delta.as_deref());
                    if text_changed {
                        self.mark_arena_column_content_dirty(column_index);
                    }
                }
            }
            CoreEvent::ArenaAttachmentAdded {
                session_id,
                column_index,
                attachment,
            } => {
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                {
                    let _ = session.push_attachment(column_index, *attachment);
                }
            }
            CoreEvent::ArenaTextWasReasoning {
                session_id,
                column_index,
            } => {
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                {
                    session.move_text_to_reasoning(column_index);
                    self.mark_arena_column_content_dirty(column_index);
                }
            }
            CoreEvent::ArenaColumnFinished {
                session_id,
                column_index,
                usage,
                latency,
                cost_usd,
                status,
            } => {
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                    && let Some(col) = session.columns.get_mut(column_index)
                {
                    let was_in_progress = col.status.is_in_progress();
                    let is_error = matches!(status, MessageStatus::Error(_));
                    col.usage = usage;
                    col.latency = latency;
                    col.cost_usd = cost_usd;
                    col.status = status;
                    if is_error && session.winner == Some(column_index) {
                        session.winner = None;
                    }
                    if was_in_progress {
                        effect.activity = self.track_arena_column_ended();
                        // The notice about a failed run is announced itself. It is shown unless
                        // the Arena is on screen.
                        let has_notice = effect.activity
                            == Some(ActivityEvent::ArenaEnded { failed: true })
                            && self.shown_source() != Some(ActivitySource::Arena);
                        if !has_notice {
                            self.announce_arena_finished();
                        }
                    }
                }
            }
            CoreEvent::ArenaRunEnded { session_id } => {
                // A history list fetched while this run was live still has its row locked.
                if let Some(row) = self
                    .arena_history
                    .sessions
                    .iter_mut()
                    .flatten()
                    .find(|row| row.id == session_id)
                {
                    row.is_running = false;
                }
            }
            CoreEvent::ArenaColumnRestarted {
                session_id,
                column_index,
                column,
            } => {
                self.submitted_arena_command.take_if(|sent| {
                    matches!(sent, AppCommand::RetryArenaColumn { session_id: id, column_index: index, .. }
                        if (*id, *index) == (session_id, column_index))
                });
                // The Stop button in the list of every window depends on this.
                if let Some(row) = self
                    .arena_history
                    .sessions
                    .iter_mut()
                    .flatten()
                    .find(|row| row.id == session_id)
                {
                    row.is_running = true;
                }
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                    && let Some(slot) = session.columns.get_mut(column_index)
                {
                    *slot = *column;
                    if session.winner == Some(column_index) {
                        session.winner = None;
                    }
                    self.mark_arena_column_content_dirty(column_index);
                    self.mark_arena_column_model_dirty(column_index);
                }
            }
            CoreEvent::BranchesAdded {
                conversation_id,
                messages,
                active_leaf,
            } => {
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    let parents: HashSet<Option<MessageId>> =
                        messages.iter().map(|m| m.parent_id).collect();
                    if let Err(err) = tree.insert_branches(messages, active_leaf) {
                        tracing::warn!(error = %err, "could not add branches to the open chat");
                    }
                    let affected_rows: Vec<MessageId> = parents
                        .into_iter()
                        .flat_map(|parent| tree.children_of(parent).to_vec())
                        .collect();
                    self.rebuild_active_path_cache();
                    self.refresh_in_chat_find_matches();
                    if active_leaf.is_some() {
                        self.reconcile_artifact_pane_for_active_branch();
                        effect.reset_scroller = Some(self.active_message_count());
                        effect.scroll_to_end = true;
                    } else {
                        // Only the branch switchers of existing siblings changed.
                        for id in affected_rows {
                            if let Some(ix) = self.active_row_index(id) {
                                effect.push_remeasure_row(ix);
                            }
                        }
                    }
                }
            }
            CoreEvent::ArenaWinnerPicked {
                session_id,
                column_index,
            } => {
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                {
                    let _ = session.pick_winner(column_index);
                }
            }
            CoreEvent::ReplyRated { reply, rating } => {
                if let Some(editor) = self
                    .rating_note_editor
                    .as_mut()
                    .filter(|editor| editor.reply == reply)
                {
                    match &rating {
                        Some(rating) => editor.thumb = rating.thumb,
                        None => self.rating_note_editor = None,
                    }
                }
                if let Some(row_ix) = self.rated_row(reply) {
                    effect.push_remeasure_row(row_ix);
                }
                match reply {
                    RatedReply::Message {
                        conversation_id,
                        message_id,
                    } => {
                        if let Some(tree) = &mut self.active_tree
                            && tree.conversation().id == conversation_id
                        {
                            tree.set_rating(message_id, rating);
                        }
                    }
                    RatedReply::ArenaColumn {
                        session_id,
                        column_index,
                    } => {
                        if let Some(session) = &mut self.arena_session
                            && session.id == session_id
                        {
                            session.set_rating(column_index, rating);
                        }
                    }
                }
            }
            CoreEvent::RatingSummaryUpdated { period, by_model } => {
                self.rating_summaries.insert(period, by_model);
            }
            CoreEvent::QuickAskDelta {
                window_id,
                request_id,
                text_delta,
                reasoning_delta: _,
            } => {
                if self.owns_quick_ask_request(window_id, request_id) {
                    self.quick_ask.response.push_str(&text_delta);
                    self.quick_ask.is_streaming = true;
                    self.quick_ask.error = None;
                } else if self.stopped_quick_ask_request(window_id, request_id) {
                    self.quick_ask.response.push_str(&text_delta);
                }
            }
            CoreEvent::QuickAskTextWasReasoning {
                window_id,
                request_id,
            } => {
                // Quick Ask shows no reasoning, as for providers that send it separately.
                if self.owns_quick_ask_request(window_id, request_id)
                    || self.stopped_quick_ask_request(window_id, request_id)
                {
                    self.quick_ask.response.clear();
                }
            }
            CoreEvent::QuickAskCompleted {
                window_id,
                request_id,
                usage,
                latency,
                pricing,
                status,
            } => {
                if self.owns_quick_ask_request(window_id, request_id) {
                    self.quick_ask.is_streaming = false;
                    self.quick_ask.active_request_id = None;
                    self.quick_ask.response_status = Some(status.clone());
                    let model = self.quick_ask_model_short_name();
                    self.announce_response_end(&status, &model);
                    if usage.is_some() {
                        self.quick_ask.usage = usage;
                    }
                    if latency.is_some() {
                        self.quick_ask.latency = latency;
                    }
                    self.quick_ask.pricing = pricing;
                    // An `EndedEarly` notice is drawn from `response_status`, so it stays with the
                    // answer when `error` is cleared or replaced.
                    if let MessageStatus::Error(err) = status {
                        self.quick_ask.error = Some(err);
                    }
                }
            }
            CoreEvent::QuickAskError {
                window_id,
                request_id,
                error,
            } => {
                if self.owns_quick_ask_request(window_id, request_id) {
                    self.quick_ask.is_streaming = false;
                    self.quick_ask.active_request_id = None;
                    self.quick_ask.response_status = Some(MessageStatus::Error(error.clone()));
                    self.announce_error(format!("Quick Ask error: {error}"));
                    self.quick_ask.error = Some(error);
                }
            }
            CoreEvent::QuickAskTriggered => {
                effect.open_quick_ask = true;
            }
            CoreEvent::ToolApprovalRequested {
                conversation_id,
                message_id,
                tool_call,
            } => {
                effect.activity = self.track_tool_call(
                    conversation_id,
                    message_id,
                    tool_call.id,
                    &tool_call.approval,
                );
                let mut matched_active = false;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    if let Some(msg) = tree.get_mut(message_id) {
                        upsert_tool_call(&mut msg.tool_calls, tool_call);
                    }
                    matched_active = true;
                }
                if matched_active {
                    self.invalidate_active_path_cache();
                    if let Some(ix) = self.active_row_index(message_id) {
                        effect.remeasure_row = Some(ix);
                    }
                }
            }
            CoreEvent::ToolCallUpdated {
                conversation_id,
                message_id,
                tool_call,
            } => {
                // Only a request makes a call wait, so an update can only settle it.
                if tool_call.approval != ToolApprovalState::Pending {
                    let _ = self.track_tool_call(
                        conversation_id,
                        message_id,
                        tool_call.id,
                        &tool_call.approval,
                    );
                }
                let mut matched_active = false;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    if let Some(msg) = tree.get_mut(message_id) {
                        upsert_tool_call(&mut msg.tool_calls, tool_call);
                    }
                    matched_active = true;
                }
                if matched_active {
                    self.invalidate_active_path_cache();
                    if let Some(ix) = self.active_row_index(message_id) {
                        effect.remeasure_row = Some(ix);
                    }
                }
            }
            CoreEvent::TokensMeasured(measurement) => self.context_gauge.apply(measurement),
            CoreEvent::McpServersUpdated { servers, tools } => {
                self.mcp_servers = servers;
                self.mcp_tools = tools;
                // An open edit form may show a server that this changed or removed.
                effect.sync_secret_store_placeholders = true;
            }
            CoreEvent::McpPausedServersUpdated { server_ids } => {
                self.mcp_paused_servers = server_ids;
            }
            CoreEvent::McpCatalogUpdated { catalog } => {
                self.mcp_catalog = catalog;
            }
            // `ShaleRootView` consumes these replies because they edit its inputs.
            CoreEvent::McpContextReady { .. }
            | CoreEvent::McpContextFailed { .. }
            | CoreEvent::McpCompletionsReady { .. } => {}
            CoreEvent::McpAuthUpdated { servers } => {
                self.mcp_auth = servers;
            }
            CoreEvent::McpElicitationsUpdated { requests } => {
                self.elicitations = requests;
            }
            CoreEvent::SearchResults {
                window_id,
                request_seq,
                query,
                hits,
                elapsed_ms,
            } => {
                if window_id != self.window_id
                    || request_seq < self.search_request_seq
                    || request_seq < self.last_applied_search_seq
                {
                    return effect;
                }
                let selected = std::mem::take(&mut self.search_is_repeat)
                    .then(|| self.filtered_search_hits())
                    .and_then(|shown| Some(shown.get(self.global_search_selected)?.message_id));
                self.last_applied_search_seq = request_seq;
                self.search_query = query;
                self.search_hits = hits;
                self.search_elapsed_ms = elapsed_ms;
                self.search_results_incomplete =
                    self.search_index_status != SearchIndexStatus::Ready;
                if let Some(selected) = selected {
                    self.global_search_selected = self
                        .filtered_search_hits()
                        .iter()
                        .position(|hit| hit.message_id == selected)
                        .unwrap_or(0);
                }
            }
            CoreEvent::SearchIndexStatusChanged { status } => {
                self.search_index_status = status;
                if status != SearchIndexStatus::Ready {
                    self.search_results_incomplete = true;
                } else if self.search_results_incomplete {
                    if self.search_query.trim().is_empty() {
                        self.search_results_incomplete = false;
                    } else {
                        effect.repeat_global_search = true;
                    }
                }
            }
            CoreEvent::SearchFailed {
                window_id,
                request_seq,
                message,
            } => {
                if window_id != self.window_id || request_seq < self.search_request_seq {
                    return effect;
                }
                self.push_notification(NotificationLevel::Error, "Search Failed", message);
            }
            CoreEvent::ModelsUpdated {
                provider_id,
                provider,
                models,
            } => {
                let model_count = models.len();
                if let Some(pid) = provider_id {
                    self.update_discovered_models(pid, &models);
                    self.models_by_provider_id.insert(pid, models.clone());
                    // A refresh replaces the saved answers in the engine as well. An old
                    // "text-only" must not hold images back once the provider stops saying so.
                    self.saved_model_vision.remove(&pid);
                }
                if provider_id.is_some() && provider == ProviderKind::OpenAiCompatible {
                    for model in models {
                        if let Some(existing) = self
                            .models
                            .iter_mut()
                            .find(|m| m.provider_kind == provider && m.id == model.id)
                        {
                            *existing = model;
                        } else {
                            self.models.push(model);
                        }
                    }
                } else {
                    self.models.retain(|m| m.provider_kind != provider);
                    self.models.extend(models);
                }
                self.invalidate_model_picker_catalog();
                self.refresh_conversation_selection();
                self.sync_active_model();
                self.resolve_refresh_models_toast_on_update(provider_id, provider, model_count);
                self.sync_default_arena_slots();
            }
            CoreEvent::LocalModelsListed {
                provider_id,
                models,
            } => {
                self.update_pending_model_delete(provider_id, &models);
                self.local_models
                    .entry(provider_id)
                    .or_default()
                    .set_installed(models);
            }
            CoreEvent::LocalModelsListFailed { provider_id, error } => self
                .local_models
                .entry(provider_id)
                .or_default()
                .set_list_error(error),
            CoreEvent::LocalModelPullProgressed {
                provider_id,
                model,
                progress,
            } => self
                .local_models
                .entry(provider_id)
                .or_default()
                .set_download(model, progress),
            CoreEvent::LocalModelPullEnded {
                provider_id,
                model,
                outcome,
            } => self
                .local_models
                .entry(provider_id)
                .or_default()
                .end_download(model, outcome),
            CoreEvent::ModelVisionSupportLoaded { support } => {
                self.saved_model_vision = support;
            }
            CoreEvent::ToolRefusalsUpdated { refusals } => self.tool_refusals = refusals,
            CoreEvent::ProvidersUpdated {
                providers,
                configured_keys,
                configured_provider_ids,
                session_only_provider_ids,
            } => {
                let shown_prices: HashMap<ProviderId, [String; 2]> = self
                    .providers
                    .iter()
                    .map(|card| (card.id, self.provider_price_texts(card)))
                    .collect();
                self.providers = providers;
                self.close_outdated_model_delete();
                let first_report = !std::mem::replace(&mut self.providers_loaded, true);
                self.configured_keys = configured_keys;
                self.configured_provider_ids = configured_provider_ids;
                self.session_only_provider_ids = session_only_provider_ids;
                self.invalidate_model_picker_catalog();
                self.without_choice(Self::link_scanned_selection);
                effect.persist_preferences = self.without_choice(|state| {
                    state.with_default_selection(Self::repair_active_provider_id)
                });
                self.without_choice(Self::adopt_local_promise_of_default);
                self.refresh_conversation_selection();
                self.sync_active_model();
                if first_report {
                    self.reset_default_arena_slots();
                } else {
                    self.sync_default_arena_slots();
                }
                effect.sync_provider_urls = true;
                // A price belongs to an address, so a new address can show or hide it. The
                // preferences often arrive before the real cards. Without a change, the fields
                // stay as they are, because the user may be typing in them.
                effect.sync_provider_prices = self.providers.iter().any(|card| {
                    shown_prices
                        .get(&card.id)
                        .is_some_and(|shown| *shown != self.provider_price_texts(card))
                });
            }
            CoreEvent::ProviderKeysUnreadable { provider_ids } => {
                // `ProvidersUpdated` follows and applies it.
                self.unreadable_key_provider_ids = provider_ids;
            }
            CoreEvent::PresetsUpdated {
                presets,
                active_preset_id,
            } => {
                effect.persist_preferences = self.replace_presets(presets, active_preset_id);
                effect.sync_model_params = true;
            }
            CoreEvent::PresetNotSaved { preset } => {
                // Every window gets this event, but only one has sent the preset.
                if let Some(index) = self.submitted_presets.iter().position(|p| *p == preset) {
                    effect.unsaved_preset = Some(self.submitted_presets.remove(index));
                }
            }
            CoreEvent::StoredDataUnreadable { data, reason } => {
                self.note_unreadable_data(data, reason);
            }
            CoreEvent::PromptTemplatesUpdated { templates } => {
                self.prompt_library = PromptLibrary::from_templates(templates);
            }
            CoreEvent::PreferencesNotSaved => self.budget_awaiting_confirmation = None,
            CoreEvent::PreferencesLoaded { mut preferences } => {
                preferences.sanitize();
                let previously_loaded = self
                    .last_loaded_preferences
                    .replace(Box::new(preferences.clone()));
                self.unconfirmed_preferences.retain(|pending| {
                    let change = &pending.change;
                    match pending.progress {
                        PreferenceSaveProgress::Waiting => true,
                        PreferenceSaveProgress::Sent => !change.is_applied_in(&preferences),
                        // Only an unchanged stored value leaves the unsaved one in place.
                        PreferenceSaveProgress::Failed => {
                            !change.is_applied_in(&preferences)
                                && previously_loaded.as_deref().is_some_and(|previous| {
                                    change.value_in(previous).is_applied_in(&preferences)
                                })
                        }
                    }
                });
                for pending in &self.unconfirmed_preferences {
                    pending.change.apply_to(&mut preferences);
                }
                let keeps_stand_in = self.keeps_stand_in_over(&preferences);
                self.language = preferences.language;
                self.send_mode = preferences.send_mode;
                self.load_theme_choice(&preferences);
                self.ui_font_scale = preferences.ui_font_scale;
                self.prose_size_px = preferences.prose_size_px;
                self.code_size_px = preferences.code_size_px;
                self.line_height = preferences.line_height;
                self.compact_density = preferences.compact_density;
                self.show_perf_chip = preferences.show_perf_chip;
                self.show_timestamps = preferences.show_timestamps;
                let hydrate_window = !self.multi_window_scoped || !self.preferences_hydrated;
                if hydrate_window {
                    self.sidebar_collapsed = preferences.sidebar_collapsed;
                    // The saved value leaves out a collapse that only makes room for
                    // the artifact pane, so keep that one while it lasts.
                    self.inspector_collapsed = preferences.inspector_collapsed
                        || self.artifact_pane.restore_inspector_on_close;
                    self.artifact_pane.open = preferences.artifact_pane_open;
                    self.artifact_pane
                        .set_width(preferences.artifact_pane_width_px);
                }
                self.preferences_hydrated = true;
                self.preference_states_before_hydration.clear();
                self.reduced_motion = preferences.reduced_motion;
                self.always_visible_focus_rings = preferences.always_visible_focus_rings;
                self.monthly_budget_usd = preferences.monthly_budget_usd;
                self.budget_warning_pct = preferences.budget_warning_pct;
                self.response_header_timeout_secs = preferences.response_header_timeout_secs;
                self.ollama = preferences.ollama.clone();
                self.confirm_over_budget_send = preferences.confirm_over_budget_send;
                effect.sync_provider_prices = self.provider_prices != preferences.provider_prices;
                self.provider_prices = preferences.provider_prices.clone();
                self.auto_title_mode = preferences.auto_title_mode;
                self.auto_title_conversations = preferences.auto_title_mode != AutoTitleMode::Off;
                self.notification_duration = preferences.notification_duration;
                self.system_notifications = preferences.system_notifications;
                self.knowledge_rag_enabled = preferences.knowledge_rag_enabled;
                self.global_quick_ask_shortcut = preferences.global_quick_ask_shortcut.clone();
                self.keep_in_tray = preferences.keep_in_tray;
                self.restore_last_conversation = preferences.restore_last_conversation;
                // An active backend has reported the shortcut that really works,
                // which a desktop portal or a refused preference can change.
                if self.global_hotkey_status.state != GlobalHotkeyState::Active {
                    self.global_hotkey_status.shortcut =
                        format_global_shortcut_display(&self.global_quick_ask_shortcut);
                }
                self.knowledge_embeddings = preferences.knowledge_embeddings.clone();
                self.web_search = preferences.web_search.clone();
                self.voice = preferences.voice.clone();
                self.always_allow_tools = preferences
                    .always_allow_tools
                    .iter()
                    .filter(|key| parse_scoped_tool_key(key).is_some())
                    .cloned()
                    .collect();
                let stored = ChatSettings::stored(&preferences);
                // The stored model and parameters are only where a new window starts: this
                // may be the echo of a choice that the user made in another window.
                if hydrate_window {
                    // Preferences hold the default for new chats. An open chat keeps its own.
                    effect.persist_preferences = self.with_default_selection(|state| {
                        // If a stand-in stays, the stored default is the one that it replaces, and
                        // only the parameters are news.
                        if !keeps_stand_in {
                            state.default_stand_in =
                                StandIn::saved(preferences.active_model_is_stand_in);
                            state.restore_provider_id(&preferences);
                            state
                                .active_scanned_url
                                .clone_from(&preferences.active_scanned_url);
                            state.active_provider = preferences.active_provider;
                            state
                                .active_model_id
                                .clone_from(&preferences.active_model_id);
                            state.link_scanned_selection();
                        }
                        state.model_params.clone_from(&preferences.model_params);
                        state.local_promise_was_adopted = false;
                        state.repair_active_provider_id()
                    });
                    self.saved_chat_settings = Some(self.chat_settings());
                    self.default_chat_settings = self.saved_chat_settings.clone();
                    self.without_choice(Self::adopt_local_promise_of_default);
                    self.refresh_conversation_selection();
                    effect.sync_model_params = true;
                    self.sync_active_model();
                } else {
                    self.default_chat_settings = Some(stored);
                }
                self.preferences_base = self.to_preferences();
                self.sync_default_arena_slots();
                effect.apply_preferences_theme = true;
                effect.sync_send_mode = Some(self.send_mode);
                effect.sync_monthly_budget = Some(self.monthly_budget_usd);
                // Older settings can still arrive between the request and its answer.
                if self
                    .budget_awaiting_confirmation
                    .take_if(|budget| (*budget - preferences.monthly_budget_usd).abs() < 1e-6)
                    .is_some()
                {
                    self.push_notification(
                        NotificationLevel::Success,
                        "Budget updated",
                        format!(
                            "Monthly budget set to {}",
                            crate::theme::format_usd(self.monthly_budget_usd)
                        ),
                    );
                }
                effect.sync_knowledge_embeddings = true;
                effect.sync_web_search = true;
                effect.sync_voice = true;
            }
            CoreEvent::AlwaysAllowChanged {
                granted,
                unsaved_revocations,
            } => {
                self.always_allow_tools = granted.into_iter().collect();
                self.unsaved_always_allow_revocations = unsaved_revocations.into_iter().collect();
            }
            CoreEvent::PreferenceChangeFailed { change } => {
                // Every window hears this, and an edit made since then has its own answer.
                for pending in &mut self.unconfirmed_preferences {
                    if pending.progress == PreferenceSaveProgress::Sent && pending.change == change
                    {
                        pending.progress = PreferenceSaveProgress::Failed;
                    }
                }
            }
            CoreEvent::WebSearchKeysUpdated {
                configured,
                session_only,
            } => {
                self.web_search_keys = configured;
                self.session_only_web_search_keys = session_only;
            }
            CoreEvent::KnowledgeFoldersUpdated { folders } => {
                self.knowledge_folders = folders
                    .into_iter()
                    .map(|f| KnowledgeFolder {
                        id: f.id,
                        name: f.name,
                        path: f.root_path,
                        indexed_files: usize::try_from(f.doc_count).unwrap_or(usize::MAX),
                        chunk_count: usize::try_from(f.chunk_count).unwrap_or(usize::MAX),
                        semantic_chunk_count: f
                            .semantic_chunk_count
                            .map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
                        enabled: f.enabled,
                        index_report: f.index_report,
                        index_state: f.index_state,
                        last_indexed_at: f.last_indexed_at,
                        storage_bytes: f.storage_bytes,
                    })
                    .collect();
                // Confirmed in another window or added from Settings meanwhile.
                let registered = &self.knowledge_folders;
                self.pending_folder_proposals
                    .retain(|proposal| !registered.iter().any(|f| f.path == proposal.path));
            }
            CoreEvent::KnowledgeFolderProposed {
                window_id,
                proposal,
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                match self
                    .pending_folder_proposals
                    .iter_mut()
                    .find(|pending| pending.path == proposal.path)
                {
                    Some(pending) => *pending = proposal,
                    None => self.pending_folder_proposals.push(proposal),
                }
            }
            CoreEvent::KnowledgeIndexProgress {
                folder_id,
                done,
                total,
            } => {
                self.knowledge_index_progress
                    .insert(folder_id, KnowledgeIndexProgress { done, total });
            }
            CoreEvent::KnowledgeIndexEnded { folder_id } => {
                self.knowledge_index_progress.remove(&folder_id);
            }
            CoreEvent::KnowledgeIndexesRunning { indexes } => {
                self.knowledge_index_progress = indexes
                    .into_iter()
                    .map(|run| {
                        let progress = KnowledgeIndexProgress {
                            done: run.done,
                            total: run.total,
                        };
                        (run.folder_id, progress)
                    })
                    .collect();
            }
            CoreEvent::ConversationKnowledgeOverridesUpdated { overrides } => {
                self.conversation_knowledge_overrides.clear();
                for entry in overrides {
                    self.conversation_knowledge_overrides
                        .entry(entry.conversation_id)
                        .or_default()
                        .insert(entry.folder_id, entry.enabled);
                }
            }
            CoreEvent::KnowledgeDisclosureRequired { provider_name } => {
                // No timeout: this stays until the user closes it.
                self.upsert_keyed_notification(
                    KNOWLEDGE_DISCLOSURE_TOAST_KEY,
                    NotificationLevel::Warning,
                    "Knowledge Excerpts Leave This Device",
                    format!(
                        "Matching excerpts from the knowledge folders that are on in a chat are sent to {provider_name} with your messages. To stop this in every chat, turn off Knowledge RAG. The composer changes folders only for the open chat. Settings > Data sets the default for all chats."
                    ),
                    None,
                );
            }
            CoreEvent::KnowledgeFolderIndexed {
                folder_id,
                doc_count,
                chunk_count,
                ..
            } => {
                if let Some(folder) = self
                    .knowledge_folders
                    .iter_mut()
                    .find(|f| f.id == folder_id)
                {
                    folder.indexed_files = usize::try_from(doc_count).unwrap_or(usize::MAX);
                    folder.chunk_count = usize::try_from(chunk_count).unwrap_or(usize::MAX);
                    // Coverage of the whole folder follows in `KnowledgeFoldersUpdated`.
                    folder.semantic_chunk_count = None;
                }
            }
            CoreEvent::KnowledgeCitationsLoaded {
                conversation_id,
                message_id,
                citations,
            } => {
                if self.active_tree.as_ref().is_some_and(|tree| {
                    tree.conversation().id == conversation_id && tree.get(message_id).is_none()
                }) {
                    // The message was deleted while its files were being checked.
                    return effect;
                }
                let mapped: Vec<KnowledgeCitation> =
                    citations.into_iter().map(KnowledgeCitation::from).collect();
                let evicted_active =
                    self.insert_message_citations(conversation_id, message_id, mapped);
                if self
                    .active_tree
                    .as_ref()
                    .is_some_and(|tree| tree.conversation().id == conversation_id)
                    && let Some(ix) = self.active_row_index(message_id)
                {
                    effect.push_remeasure_row(ix);
                }
                for evicted_id in evicted_active {
                    if let Some(evicted_ix) = self.active_row_index(evicted_id) {
                        effect.push_remeasure_row(evicted_ix);
                    }
                }
            }
            CoreEvent::KnowledgePreviewResults { query, hits } => {
                let matches_active = self.mention_trigger.as_ref().is_some_and(|t| {
                    t.category == Some(MentionCategory::Knowledge)
                        && t.filter.trim().eq_ignore_ascii_case(query.trim())
                });
                if matches_active {
                    self.knowledge_preview_hits = hits;
                    let len = self.mention_entries().len();
                    if self.mention_selected >= len {
                        self.mention_selected = 0;
                    }
                }
            }
            CoreEvent::IndexedFilesLoaded { files } => {
                self.indexed_file_match_keys = files
                    .iter()
                    .map(|file| IndexedFileMatchKeys {
                        relative_path: fold_for_match(&file.relative_path),
                        folder_name: fold_for_match(&file.folder_name),
                    })
                    .collect();
                self.indexed_files = files;
            }
            // The root view has already turned away files for another window or chat.
            CoreEvent::ContextAttachmentReady {
                window_id,
                attachment,
                source_url,
                ..
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                // A page belongs to the composer contents that asked for it, which Edit & Branch
                // may have set aside or discarded while the page was loading.
                let limits = self.active_request_limits();
                match source_url {
                    Some(url) => {
                        if let Some(draft) = self
                            .stashed_composer_draft
                            .as_mut()
                            .filter(|draft| draft.pending_url_fetches.contains(&url))
                        {
                            draft.pending_url_fetches.retain(|u| u != &url);
                            match limits.check_new_attachment(&draft.attachments, &attachment) {
                                Ok(()) => draft.attachments.push(attachment),
                                Err(refusal) => {
                                    self.notify_attachment_refused(attachment.name, refusal);
                                }
                            }
                        } else if self.pending_url_fetches.contains(&url) {
                            self.pending_url_fetches.retain(|u| u != &url);
                            self.attach_to_composer(attachment);
                        }
                    }
                    None => {
                        self.attach_to_composer(attachment);
                    }
                }
            }
            CoreEvent::ContextAttachmentFailed {
                window_id,
                label,
                error,
                source_url,
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                if let Some(url) = source_url {
                    self.pending_url_fetches.retain(|u| u != &url);
                    if let Some(draft) = self.stashed_composer_draft.as_mut() {
                        draft.pending_url_fetches.retain(|u| u != &url);
                    }
                    self.push_notification(NotificationLevel::Warning, "URL Context Error", error);
                } else {
                    self.push_notification(
                        NotificationLevel::Warning,
                        "Attachment Skipped",
                        format!("{label}: {error}"),
                    );
                }
            }
            CoreEvent::DictationUpdated { session_id, status } => {
                self.apply_dictation_status(session_id, status, &mut effect);
            }
            CoreEvent::ReadAloudUpdated {
                session_id,
                message_id,
                status,
            } => self.apply_read_aloud_status(session_id, message_id, status),
            CoreEvent::AudioModelsListed {
                capability, models, ..
            } => {
                self.audio_models.insert(capability, models);
            }
            CoreEvent::UpdateCheckCompleted { status } => {
                self.update_check_result = Some(status.clone());
                self.update_check_status = Some(match status {
                    UpdateCheckStatus::UpToDate { current_version } => format!(
                        "You are up to date (Shale v{current_version} · SHA-256 verified release channel)."
                    ),
                    UpdateCheckStatus::UpdateAvailable {
                        latest_version,
                        tag,
                        ..
                    } => format!("Update available: Shale v{latest_version} ({tag})."),
                    UpdateCheckStatus::Error { message } => {
                        format!("Update check failed: {message}")
                    }
                });
            }
            CoreEvent::GlobalHotkeyStatusUpdated { status } => {
                if status.state == GlobalHotkeyState::Error {
                    self.global_shortcut_conflict = status.diagnostic.clone();
                } else {
                    self.global_shortcut_conflict = None;
                }
                self.global_hotkey_status = status;
            }
            CoreEvent::LocalRuntimesDiscovered { runtimes } => {
                self.local_discovery_in_progress = false;
                self.local_ollama_detected = runtimes
                    .iter()
                    .any(|r| r.online && r.kind == ProviderKind::Ollama);
                self.discovered_runtimes = runtimes;
                self.invalidate_model_picker_catalog();
                self.local_runtimes_probed = true;
                self.sync_active_model();
                self.sync_default_arena_slots();
            }
            CoreEvent::ExternalConfigImported {
                source_app,
                mcp_servers_imported,
                providers_imported,
            } => {
                self.last_external_config_import =
                    Some((source_app, mcp_servers_imported, providers_imported));
            }
            CoreEvent::HtmlExportReported { report } => {
                self.apply_html_export_report(report);
            }
            CoreEvent::ImportCompleted { summary } => {
                // The engine follows only the newest selection, so a reload must not
                // replace a chat that was just clicked or is being created.
                let creating = self.pending_create_request_id.is_some();
                effect.reload_conversation = self
                    .pending_conversation_id
                    .or_else(|| self.active_tree.as_ref().map(|t| t.conversation().id))
                    .filter(|id| !creating && summary.merged_conversations.contains(id));
                self.last_import_summary = Some(summary);
            }
            CoreEvent::DatabaseRestoreChanged { prepared } => {
                self.database_restore_prepared = prepared;
            }
            CoreEvent::SyncStatusChanged { status } => {
                self.sync_status = status;
            }
            CoreEvent::ConversationsSynced { conversation_ids } => {
                // An inline edit that the user is typing survives the reload. The engine
                // follows only the newest selection, so a reload must not replace a chat
                // that was just clicked or is being created.
                let creating = self.pending_create_request_id.is_some();
                effect.reload_conversation = self
                    .pending_conversation_id
                    .or_else(|| self.active_tree.as_ref().map(|t| t.conversation().id))
                    .filter(|id| !creating && conversation_ids.contains(id));
            }
            CoreEvent::CostSummaryUpdated {
                period,
                summary,
                monthly_summary,
            } => {
                if let Some(monthly) = monthly_summary {
                    self.monthly_cost_summary = monthly.clone();
                    self.cost_summaries.insert(CostPeriod::ThisMonth, monthly);
                } else if period == CostPeriod::ThisMonth {
                    self.monthly_cost_summary = summary.clone();
                }
                self.cost_summaries.insert(period, summary.clone());
                if period == self.cost_period {
                    self.cost_summary = summary;
                }
            }
            CoreEvent::UsageByDayUpdated { period, usage } => {
                self.usage_charts.insert(period, Arc::new(usage.chart()));
                self.usage_failures.remove(&period);
                // An answer for another window can mean that this window's own was lost
                // with other skipped events, so it may ask again if its chart is missing.
                self.awaited_usage_period = None;
            }
            CoreEvent::UsageByDayFailed { period } => {
                self.usage_failures.insert(period);
                self.awaited_usage_period = None;
            }
            CoreEvent::ThemesImported { themes } => {
                for theme in themes {
                    // The preferences may have arrived before the active theme did, or the
                    // active theme was imported again. Built-in themes win on equal names.
                    if theme.name == self.active_theme_name && !is_builtin_theme_name(&theme.name) {
                        effect.imported_theme = Some(theme.clone());
                    }
                    if let Some(slot) = self.custom_themes.iter_mut().find(|t| t.name == theme.name)
                    {
                        *slot = theme;
                    } else {
                        self.custom_themes.push(theme);
                    }
                }
            }
            CoreEvent::SecretStoreStatusChanged { volatile, .. } => {
                if self.secret_store_volatile != volatile {
                    effect.sync_secret_store_placeholders = true;
                }
                self.secret_store_volatile = volatile;
            }
            CoreEvent::BudgetThresholdCrossed {
                scope: _,
                threshold_pct: _,
                current_spend_usd: _,
                budget_usd: _,
            } => {
                // Engine already emits a corresponding Notification toast; UI
                // spend meter derives live status directly from monthly_cost_summary.
            }
            CoreEvent::BranchCompacted {
                conversation_id, ..
            } => {
                if self.compacting_conversation_id.is_none()
                    || self.compacting_conversation_id == Some(conversation_id)
                {
                    self.compacting_conversation_id = None;
                }
                self.sync_compaction_in_progress();
                if self
                    .active_tree
                    .as_ref()
                    .is_some_and(|t| t.conversation().id == conversation_id)
                {
                    self.context_budget_popover_open = false;
                }
            }
            CoreEvent::BranchCompactionFailed {
                conversation_id, ..
            } => {
                if self.compacting_conversation_id.is_none()
                    || self.compacting_conversation_id == Some(conversation_id)
                {
                    self.compacting_conversation_id = None;
                }
                self.sync_compaction_in_progress();
            }
            // The view that sent the command handles the answer.
            CoreEvent::SaveDestinationChecked { .. }
            | CoreEvent::LibraryTransferUpdated { .. }
            | CoreEvent::ExportNeedsReplaceConfirmation { .. } => {}
            CoreEvent::Notification {
                level,
                title,
                message,
            } => {
                if let Some(key) = self.refresh_models_toast_key_for(&title) {
                    self.resolve_keyed_notification(&key, level, title, message);
                } else if level == NotificationLevel::Info && is_import_progress_title(&title) {
                    self.show_import_progress(title, message);
                } else {
                    // The result of an import takes the place of its progress toast.
                    if !is_import_result_title(&title)
                        || !self.resolve_keyed_notification(
                            IMPORT_PROGRESS_TOAST_KEY,
                            level,
                            title.as_str(),
                            message.as_str(),
                        )
                    {
                        self.push_notification(level, title, message);
                    }
                }
            }
            CoreEvent::WindowNotification {
                window_id,
                level,
                title,
                message,
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                // No other window shows this toast, so none can announce it.
                self.toasts_announced_elsewhere = false;
                self.push_notification(level, title, message);
            }
        }
        effect
    }

    fn is_active_conversation_citation(&self, message_id: MessageId) -> bool {
        let Some(tree) = self.active_tree.as_ref() else {
            return false;
        };
        let active_conv_id = tree.conversation().id;
        self.message_citation_conversations
            .get(&message_id)
            .is_some_and(|&conv_id| conv_id == active_conv_id)
            || tree.get(message_id).is_some()
    }

    fn remove_message_citation(&mut self, message_id: MessageId) {
        self.message_citations.remove(&message_id);
        self.message_citation_conversations.remove(&message_id);
        self.expanded_sources.remove(&message_id);
    }

    /// Citations to show with `message`: the cached ones, which know the state of the
    /// files, or else the ones saved with the message.
    #[must_use]
    pub fn citations_for_message(&self, message: &Message) -> Cow<'_, [KnowledgeCitation]> {
        match self.message_citations.get(&message.id) {
            Some(cached) if !cached.is_empty() => Cow::Borrowed(cached),
            _ => message
                .citations
                .iter()
                .cloned()
                .map(KnowledgeCitation::from)
                .collect(),
        }
    }

    /// Inserts or replaces RAG citations for `message_id` under `conversation_id`, refreshes
    /// its recency order, and enforces [`MAX_CACHED_MESSAGE_CITATIONS`] while preserving
    /// active-conversation citations ahead of inactive ones.
    ///
    /// Returns any message IDs belonging to the active conversation that were evicted to
    /// enforce the cache bound, so callers can invalidate their cached virtual-list heights.
    pub fn insert_message_citations(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        citations: Vec<KnowledgeCitation>,
    ) -> Vec<MessageId> {
        self.message_citation_order.retain(|&id| id != message_id);
        if citations.is_empty() {
            self.remove_message_citation(message_id);
            return Vec::new();
        }
        self.message_citations.insert(message_id, citations);
        self.message_citation_conversations
            .insert(message_id, conversation_id);
        self.message_citation_order.push_back(message_id);
        self.enforce_message_citations_cap()
    }

    /// Prunes all cached citations associated with `conversation_id`, covering both tracked
    /// entries from any conversation and any untracked entries present in the active tree.
    fn prune_conversation_citations(&mut self, conversation_id: ConversationId) {
        let mut to_remove: Vec<MessageId> = self
            .message_citation_conversations
            .iter()
            .filter_map(|(&msg_id, &conv_id)| (conv_id == conversation_id).then_some(msg_id))
            .collect();

        if let Some(tree) = self.active_tree.as_ref()
            && tree.conversation().id == conversation_id
        {
            for msg in tree.all_messages() {
                if self.message_citations.contains_key(&msg.id) {
                    to_remove.push(msg.id);
                }
            }
        }

        if to_remove.is_empty() {
            return;
        }

        let remove_set: HashSet<MessageId> = to_remove.into_iter().collect();
        for msg_id in &remove_set {
            self.remove_message_citation(*msg_id);
        }
        self.message_citation_order
            .retain(|id| !remove_set.contains(id));
    }

    /// Promotes cached citations belonging to the active conversation to the most-recent end
    /// of the eviction queue so revisiting a thread refreshes its recency.
    fn touch_active_conversation_citations(&mut self) {
        let Some(tree) = self.active_tree.as_ref() else {
            return;
        };
        let active_conv_id = tree.conversation().id;

        let mut untracked_active = Vec::new();
        for msg in tree.all_messages() {
            if self.message_citations.contains_key(&msg.id)
                && !self.message_citation_conversations.contains_key(&msg.id)
            {
                untracked_active.push(msg.id);
            }
        }
        for msg_id in untracked_active {
            self.message_citation_conversations
                .insert(msg_id, active_conv_id);
            if !self.message_citation_order.contains(&msg_id) {
                self.message_citation_order.push_back(msg_id);
            }
        }

        let mut inactive = VecDeque::with_capacity(self.message_citation_order.len());
        let mut active = Vec::new();
        while let Some(msg_id) = self.message_citation_order.pop_front() {
            if !self.message_citations.contains_key(&msg_id) {
                self.message_citation_conversations.remove(&msg_id);
                continue;
            }
            if self.is_active_conversation_citation(msg_id) {
                active.push(msg_id);
            } else {
                inactive.push_back(msg_id);
            }
        }
        for msg_id in active {
            inactive.push_back(msg_id);
        }
        self.message_citation_order = inactive;
    }

    /// Enforces [`MAX_CACHED_MESSAGE_CITATIONS`] by evicting least-recently-used inactive
    /// conversation citations first, and only evicting oldest active-conversation citations
    /// if the active conversation alone exceeds the cap.
    ///
    /// Returns any evicted message IDs that belonged to the active conversation so callers
    /// can invalidate their cached timeline row heights.
    fn enforce_message_citations_cap(&mut self) -> Vec<MessageId> {
        self.message_citation_order
            .retain(|id| self.message_citations.contains_key(id));
        self.message_citation_conversations
            .retain(|id, _| self.message_citations.contains_key(id));

        if self.message_citations.len() <= MAX_CACHED_MESSAGE_CITATIONS {
            return Vec::new();
        }

        // Pass 1: evict oldest tracked entries belonging to inactive conversations.
        let mut retained = VecDeque::with_capacity(self.message_citation_order.len());
        while let Some(msg_id) = self.message_citation_order.pop_front() {
            if self.message_citations.len() > MAX_CACHED_MESSAGE_CITATIONS
                && !self.is_active_conversation_citation(msg_id)
            {
                self.remove_message_citation(msg_id);
            } else {
                retained.push_back(msg_id);
            }
        }
        self.message_citation_order = retained;

        // Pass 1b: evict any untracked inactive entries inserted directly into `message_citations`.
        if self.message_citations.len() > MAX_CACHED_MESSAGE_CITATIONS {
            let tracked: HashSet<MessageId> = self.message_citation_order.iter().copied().collect();
            let excess = self.message_citations.len() - MAX_CACHED_MESSAGE_CITATIONS;
            let untracked_inactive: Vec<MessageId> = self
                .message_citations
                .keys()
                .copied()
                .filter(|id| !tracked.contains(id) && !self.is_active_conversation_citation(*id))
                .take(excess)
                .collect();
            for msg_id in untracked_inactive {
                self.remove_message_citation(msg_id);
            }
        }

        // Pass 2: strict bound — if the active conversation alone exceeds the cap, evict its
        // oldest entries so memory never grows unboundedly.
        let mut evicted_active = Vec::new();
        while self.message_citations.len() > MAX_CACHED_MESSAGE_CITATIONS {
            let Some(evicted_id) = self
                .message_citation_order
                .pop_front()
                .or_else(|| self.message_citations.keys().next().copied())
            else {
                break;
            };
            let was_active = self.is_active_conversation_citation(evicted_id);
            self.remove_message_citation(evicted_id);
            if was_active {
                evicted_active.push(evicted_id);
            }
        }
        evicted_active
    }

    /// Records a token-rate sample for the live streaming sparkline (max 40 samples).
    pub fn push_token_rate_sample(&mut self, tps: f32) {
        if self.token_rate_samples.len() >= 40 {
            self.token_rate_samples.remove(0);
        }
        self.token_rate_samples.push(tps.max(0.0));
    }

    /// Returns the deterministic correlation key for a provider's model-refresh progress toast.
    #[must_use]
    pub fn refresh_models_toast_key(provider_id: ProviderId) -> String {
        format!("refresh-models:{provider_id}")
    }

    /// Whether a command that names an existing message must wait because a deletion in the open
    /// conversation is still running. Tells the user why when it must.
    ///
    /// Ordinary messages need no hold: the engine queues them behind the deletion and adds them
    /// to whatever branch is active then.
    pub fn hold_send_during_deletion(&mut self) -> bool {
        let deleting = self.active_conversation_id().is_some_and(|active| {
            self.deleting_messages
                .iter()
                .any(|(conversation_id, _)| *conversation_id == active)
        });
        if deleting {
            self.push_notification(
                NotificationLevel::Info,
                "Message Not Sent",
                "A message in this conversation is still being deleted. Try again in a moment.",
            );
        }
        deleting
    }

    /// Records how "Copy plain" ended. Only a reply that was really converted is marked as
    /// copied. Otherwise its Markdown is on the clipboard, and a notification says so.
    pub fn set_plain_copy_result(&mut self, message_id: MessageId, converted: bool) {
        self.copied_message_id = None;
        self.copied_plain_message_id = converted.then_some(message_id);
        if !converted {
            self.push_notification(
                NotificationLevel::Warning,
                "Copied as Markdown",
                "This reply could not be converted to plain text, so it was copied with its Markdown formatting.",
            );
        }
    }

    /// Keeps the saved file of the last export when the same export is only counted again, and
    /// ignores a count that the user has made obsolete by choosing something else. Counts run at
    /// the same time, so an older one can end last.
    fn apply_html_export_report(&mut self, mut report: HtmlExportReport) {
        let is_current = report.options == self.html_export_options
            && Some(report.conversation_id) == self.active_conversation_id();
        if report.saved_path.is_none() && !is_current {
            return;
        }
        if report.saved_path.is_none()
            && let Some(last) = &self.last_html_export
            && last.conversation_id == report.conversation_id
            && last.options == report.options
        {
            report.saved_path.clone_from(&last.saved_path);
        }
        self.last_html_export = Some(report);
    }

    /// Appends a transient notification toast, coalescing identical active toasts with a count
    /// badge and capping the visible stack to 3 items.
    pub fn push_notification(
        &mut self,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
    ) {
        let title = title.into();
        let message = message.into();
        let duration = self.toast_duration_ms(level);
        self.record_notification(level, &title, &message);
        if let Some(idx) = self.notifications.iter().position(|t| {
            t.key.is_none() && t.level == level && t.title == title && t.message == message
        }) {
            let mut existing = self.notifications.remove(idx);
            existing.count = existing.count.saturating_add(1);
            existing.remaining_ms = duration;
            existing.paused = false;
            self.notifications.push(existing);
            return;
        }
        self.make_room_for_notification();
        let id = self.next_toast_id;
        self.next_toast_id = self.next_toast_id.saturating_add(1);
        self.notifications.push(ToastMessage {
            id,
            key: None,
            level,
            title,
            message,
            count: 1,
            remaining_ms: duration,
            paused: false,
            opens: None,
        });
    }

    /// Auto-dismiss duration for a new toast under the user's notification duration preference.
    fn toast_duration_ms(&self, level: NotificationLevel) -> Option<u64> {
        self.notification_duration
            .apply(default_toast_duration_ms(level))
    }

    /// Shows the running totals of an import in one toast that is updated in place.
    ///
    /// Progress is less important than anything else on screen, so it never pushes out a
    /// warning or an error: when only those are visible, it is not shown.
    fn show_import_progress(&mut self, title: String, message: String) {
        if let Some(toast) = self
            .notifications
            .iter_mut()
            .find(|t| t.key.as_deref() == Some(IMPORT_PROGRESS_TOAST_KEY))
        {
            toast.title = title;
            toast.message = message;
            toast.remaining_ms = self.notification_duration.apply(TOAST_PROGRESS_DURATION_MS);
            return;
        }
        if self.notifications.len() >= 3 {
            let Some(replaceable) = self.notifications.iter().position(|t| {
                t.key.is_none()
                    && matches!(
                        t.level,
                        NotificationLevel::Info | NotificationLevel::Success
                    )
            }) else {
                return;
            };
            self.notifications.remove(replaceable);
        }
        self.upsert_keyed_notification(
            IMPORT_PROGRESS_TOAST_KEY,
            NotificationLevel::Info,
            title,
            message,
            Some(TOAST_PROGRESS_DURATION_MS),
        );
    }

    /// Drops the oldest toasts above the stack limit. Startup notices and the knowledge notice
    /// stay, because only the user may dismiss them. Other toasts without a timer remain in the
    /// notification log.
    fn make_room_for_notification(&mut self) {
        while self.notifications.len() >= 3
            && let Some(oldest) = self.notifications.iter().position(|toast| {
                !toast.is_startup_notice()
                    && toast.key.as_deref() != Some(KNOWLEDGE_DISCLOSURE_TOAST_KEY)
            })
        {
            self.notifications.remove(oldest);
        }
    }

    /// Shows a startup notice that stays until the user dismisses it.
    ///
    /// With an `acknowledge_id`, dismissing it also yields a command that records
    /// the notice as dealt with (see [`Self::dismiss_notification`]).
    pub fn push_startup_notice(
        &mut self,
        acknowledge_id: Option<&str>,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
    ) {
        let title = title.into();
        let key = match acknowledge_id {
            Some(id) => format!("{ACKNOWLEDGED_NOTICE_KEY_PREFIX}{id}"),
            None => format!("{STARTUP_NOTICE_KEY_PREFIX}{title}"),
        };
        self.upsert_keyed_notification(key, level, title, message, None);
    }

    /// Inserts or replaces a keyed progress notification toast in place.
    ///
    /// Progress is announced but not logged: only the outcome that resolves it is worth keeping.
    pub fn upsert_keyed_notification(
        &mut self,
        key: impl Into<String>,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
        duration_ms: Option<u64>,
    ) {
        let key = key.into();
        let title = title.into();
        let message = message.into();
        // A notice without a duration is not progress: no outcome will be logged for it later.
        let is_progress = duration_ms.is_some();
        let duration_ms = duration_ms.and_then(|ms| self.notification_duration.apply(ms));
        if !is_progress {
            self.record_notification(level, &title, &message);
        } else if !self.toasts_announced_elsewhere {
            self.announce_start(
                AnnouncedAction::Progress(key.clone()),
                format!("{title}: {message}"),
            );
        }
        if let Some(idx) = self
            .notifications
            .iter()
            .position(|t| t.key.as_deref() == Some(key.as_str()))
        {
            let mut existing = self.notifications.remove(idx);
            existing.level = level;
            existing.title = title;
            existing.message = message;
            existing.count = 1;
            existing.remaining_ms = duration_ms;
            existing.paused = false;
            self.notifications.push(existing);
            return;
        }
        self.make_room_for_notification();
        let id = self.next_toast_id;
        self.next_toast_id = self.next_toast_id.saturating_add(1);
        self.notifications.push(ToastMessage {
            id,
            key: Some(key),
            level,
            title,
            message,
            count: 1,
            remaining_ms: duration_ms,
            paused: false,
            opens: None,
        });
    }

    /// Replaces an active keyed progress toast with its final resolved notification.
    ///
    /// Returns `true` if a matching keyed toast was found and updated.
    pub fn resolve_keyed_notification(
        &mut self,
        key: &str,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
    ) -> bool {
        let Some(idx) = self
            .notifications
            .iter()
            .position(|t| t.key.as_deref() == Some(key))
        else {
            return false;
        };
        let duration = self.toast_duration_ms(level);
        let title = title.into();
        let message = message.into();
        let mut resolved = self.notifications.remove(idx);
        // After the progress toast is gone, so that its waiting announcement is dropped.
        self.record_notification(level, &title, &message);
        resolved.key = None;
        resolved.level = level;
        resolved.title = title;
        resolved.message = message;
        resolved.count = 1;
        resolved.remaining_ms = duration;
        resolved.paused = false;
        self.notifications.push(resolved);
        true
    }

    fn resolve_refresh_models_toast_on_update(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_count: usize,
    ) {
        let matched = if let Some(pid) = provider_id {
            let key = Self::refresh_models_toast_key(pid);
            let exists = self
                .notifications
                .iter()
                .any(|t| t.key.as_deref() == Some(key.as_str()));
            exists.then(|| {
                let name = self
                    .providers
                    .iter()
                    .find(|p| p.id == pid)
                    .map(|p| p.display_name.clone())
                    .unwrap_or_else(|| provider.display_name().to_owned());
                (key, name)
            })
        } else {
            self.providers.iter().find_map(|p| {
                if p.kind != provider {
                    return None;
                }
                let key = Self::refresh_models_toast_key(p.id);
                self.notifications
                    .iter()
                    .any(|t| t.key.as_deref() == Some(key.as_str()))
                    .then(|| (key, p.display_name.clone()))
            })
        };

        if let Some((key, provider_name)) = matched {
            // Only the window that asked for the refresh shows this toast, so no other window can
            // announce it.
            self.toasts_announced_elsewhere = false;
            self.resolve_keyed_notification(
                &key,
                NotificationLevel::Success,
                "Models refreshed",
                format!("{provider_name} · {}", format_model_count(model_count)),
            );
        }
    }

    fn find_refresh_models_toast_key_by_name(&self, provider_name: &str) -> Option<String> {
        let needle = format!("Querying {provider_name} catalog");
        if let Some(key) = self.notifications.iter().find_map(|t| {
            let k = t.key.as_deref()?;
            (k.starts_with("refresh-models:") && t.message == needle).then(|| k.to_owned())
        }) {
            return Some(key);
        }
        self.providers.iter().find_map(|p| {
            if p.display_name != provider_name && p.kind.display_name() != provider_name {
                return None;
            }
            let key = Self::refresh_models_toast_key(p.id);
            self.notifications
                .iter()
                .any(|t| t.key.as_deref() == Some(key.as_str()))
                .then_some(key)
        })
    }

    /// Whether a routed notice belongs in this window: it is about the open conversation, or
    /// answers something this window asked for or still shows as in progress.
    #[must_use]
    pub fn notice_belongs_here(&self, notice: &Notice) -> bool {
        match notice.scope {
            NoticeScope::App => self.refresh_models_toast_key_for(&notice.title).is_some(),
            NoticeScope::Window(window_id) => window_id == self.window_id,
            NoticeScope::Conversation(id) => self.active_conversation_id() == Some(id),
        }
    }

    fn refresh_models_toast_key_for(&self, title: &str) -> Option<String> {
        let provider_name = title
            .strip_suffix(" Model Refresh Failed")
            .or_else(|| title.strip_suffix(" Configuration Error"))?;
        self.find_refresh_models_toast_key_by_name(provider_name)
    }

    /// Sets whether a toast's auto-dismiss timer is paused (e.g. while hovered).
    /// Returns `true` if the pause state changed.
    pub fn set_notification_paused(&mut self, id: u64, paused: bool) -> bool {
        if let Some(toast) = self.notifications.iter_mut().find(|t| t.id == id)
            && toast.paused != paused
        {
            toast.paused = paused;
            return true;
        }
        false
    }

    /// Returns `true` if any active toast has a finite auto-dismiss countdown.
    #[must_use]
    pub fn has_expiring_notifications(&self) -> bool {
        self.notifications.iter().any(|t| t.remaining_ms.is_some())
    }

    /// Advances active (non-paused) toast timers by `elapsed_ms` and removes expired toasts.
    /// Returns `true` if at least one toast was dismissed.
    pub fn advance_notification_timers(&mut self, elapsed_ms: u64) -> bool {
        let before = self.notifications.len();
        for toast in &mut self.notifications {
            if !toast.paused
                && let Some(rem) = &mut toast.remaining_ms
            {
                *rem = rem.saturating_sub(elapsed_ms);
            }
        }
        self.notifications.retain(|t| t.remaining_ms != Some(0));
        self.notifications.len() != before
    }

    /// Dismisses a single toast notification by its monotonic identifier.
    ///
    /// Returns the command that records the dismissal, if the notice asks for one.
    #[must_use]
    pub fn dismiss_notification(&mut self, id: u64) -> Option<AppCommand> {
        let index = self.notifications.iter().position(|t| t.id == id)?;
        let key = self.notifications.remove(index).key?;
        if key == KNOWLEDGE_DISCLOSURE_TOAST_KEY {
            return Some(AppCommand::AcknowledgeKnowledgeDisclosure);
        }
        let id = key.strip_prefix(ACKNOWLEDGED_NOTICE_KEY_PREFIX)?.to_owned();
        Some(AppCommand::AcknowledgeStartupNotice { id })
    }

    /// Returns conversation IDs in exact sidebar display order (Pinned -> open Folders -> Today ->
    /// Yesterday -> Previous 7 days -> Previous 30 days -> months).
    #[must_use]
    pub fn visible_sidebar_conversation_ids(&self) -> Vec<ConversationId> {
        self.ensure_sidebar_cache();
        self.sidebar_cache.borrow().visible_conversation_ids.clone()
    }

    /// Advances this window's monotonic Global Search sequence, records the active
    /// query locally, and returns a window-scoped [`AppCommand::SearchConversations`].
    #[must_use]
    pub fn begin_global_search(&mut self, query: String, limit: usize) -> AppCommand {
        let request_seq = self.search_request_seq.saturating_add(1);
        self.search_request_seq = request_seq;
        self.search_query = query.clone();
        self.global_search_selected = 0;
        self.search_is_repeat = false;
        AppCommand::SearchConversations {
            window_id: self.window_id,
            request_seq,
            query,
            limit,
        }
    }

    /// Searches for the current query again, keeping the selected hit.
    #[must_use]
    pub fn repeat_global_search(&mut self, limit: usize) -> AppCommand {
        let selected = self.global_search_selected;
        // A new query still on its way has no answer yet whose selection could be kept.
        let is_repeat =
            self.search_is_repeat || self.last_applied_search_seq == self.search_request_seq;
        let command = self.begin_global_search(self.search_query.clone(), limit);
        self.global_search_selected = selected;
        self.search_is_repeat = is_repeat;
        command
    }

    /// Drops the Global Search hits of a conversation in which something was deleted: their
    /// snippets and titles can hold the deleted text. Returns whether the search must be
    /// repeated, which brings the hits that still exist back.
    ///
    /// The tree of the conversation may not be loaded here, so this cannot tell which of its
    /// messages are gone.
    fn drop_search_hits_of(&mut self, conversation_id: ConversationId) -> bool {
        let selected = self
            .filtered_search_hits()
            .get(self.global_search_selected)
            .map(|hit| hit.message_id);
        let shown = self.search_hits.len();
        self.search_hits
            .retain(|hit| hit.conversation_id != conversation_id);
        let dropped = self.search_hits.len() != shown;
        if dropped {
            self.global_search_selected = self
                .filtered_search_hits()
                .iter()
                .position(|hit| Some(hit.message_id) == selected)
                .unwrap_or(0);
        }
        // An answer still on its way may have been read before the deletion.
        let answer_on_its_way = self.last_applied_search_seq < self.search_request_seq;
        (dropped || answer_on_its_way) && !self.search_query.trim().is_empty()
    }

    /// Forgets what a missed deletion event would have removed. Returns whether Global Search
    /// must be repeated. The caller then asks the engine for the current state, which also
    /// announces deletions that are still waiting.
    pub(crate) fn forget_after_missed_events(&mut self) -> bool {
        self.deleting_messages.clear();
        self.unsaved_reply_ids.clear();
        self.search_hits.clear();
        self.global_search_selected = 0;
        !self.search_query.trim().is_empty()
    }

    /// Text that tells the user why Global Search can miss messages, if it can.
    #[must_use]
    pub fn search_incomplete_notice(&self) -> Option<String> {
        if !self.search_results_incomplete {
            return None;
        }
        Some(match self.search_index_status {
            SearchIndexStatus::Updating { percent } => format!(
                "Preparing older messages for search ({percent}% done). Results may be incomplete."
            ),
            SearchIndexStatus::Paused => "Some older messages are not prepared for search yet, \
                 so results may be incomplete. Shale continues the next time it starts."
                .to_owned(),
            // The repeated search has not answered yet.
            SearchIndexStatus::Ready => "These results may be missing older messages.".to_owned(),
        })
    }

    /// Returns global search hits filtered by active role and `Has Code` chips.
    #[must_use]
    pub fn filtered_search_hits(&self) -> Vec<SearchHit> {
        self.search_hits
            .iter()
            .filter(|hit| {
                let role_ok = self.global_search_role_filter.is_none_or(|r| hit.role == r);
                let code_ok = !self.global_search_has_code_only
                    || search_hit_has_code(hit, self.active_tree.as_ref());
                role_ok && code_ok
            })
            .cloned()
            .collect()
    }

    /// Recomputes every case-insensitive occurrence along the active branch for In-Chat Find.
    ///
    /// Scans each message's collapsible `reasoning` (if present) followed by `content`,
    /// preserving top-to-bottom visual reading order so `1 / N` counts every occurrence
    /// across all messages rather than just matching message rows.
    ///
    /// Also builds an O(1) `MessageId -> Range<usize>` index and a sorted list of matched
    /// row indices so rendering visible rows and targeted scroller remeasurement avoid
    /// scanning the full match list or remeasuring unaffected rows.
    pub fn recompute_in_chat_find_matches(&mut self) {
        let query = self.in_chat_find_query.trim();
        if query.is_empty() {
            self.in_chat_find_matches.clear();
            self.in_chat_find_matches_by_message.clear();
            self.in_chat_find_matched_rows.clear();
            self.in_chat_find_current = 0;
            self.highlighted_message_id = None;
            return;
        }

        let lower_needle = lowercase_find_needle(query);
        if lower_needle.is_empty() {
            self.in_chat_find_matches.clear();
            self.in_chat_find_matches_by_message.clear();
            self.in_chat_find_matched_rows.clear();
            self.in_chat_find_current = 0;
            self.highlighted_message_id = None;
            return;
        }

        let mut matches = Vec::new();
        let mut by_message: HashMap<MessageId, Range<usize>> = HashMap::new();
        let mut matched_rows: Vec<usize> = Vec::new();
        let mut lower_buf = String::new();

        for (row_ix, msg) in self.active_messages().iter().enumerate() {
            let msg_start = matches.len();
            if let Some(reasoning) = msg.reasoning.as_deref() {
                find_case_insensitive_ranges_with_needle(
                    reasoning,
                    query,
                    &lower_needle,
                    &mut lower_buf,
                    |range| {
                        matches.push(InChatFindMatch {
                            row_ix,
                            message_id: msg.id,
                            field: InChatFindField::Reasoning,
                            start: range.start,
                            end: range.end,
                        });
                    },
                );
            }
            find_case_insensitive_ranges_with_needle(
                &msg.content,
                query,
                &lower_needle,
                &mut lower_buf,
                |range| {
                    matches.push(InChatFindMatch {
                        row_ix,
                        message_id: msg.id,
                        field: InChatFindField::Content,
                        start: range.start,
                        end: range.end,
                    });
                },
            );
            let msg_end = matches.len();
            if msg_end > msg_start {
                by_message.insert(msg.id, msg_start..msg_end);
                matched_rows.push(row_ix);
            }
        }

        self.in_chat_find_matches = matches;
        self.in_chat_find_matches_by_message = by_message;
        self.in_chat_find_matched_rows = matched_rows;
        if self.in_chat_find_matches.is_empty() {
            self.in_chat_find_current = 0;
            self.highlighted_message_id = None;
        } else {
            if self.in_chat_find_current >= self.in_chat_find_matches.len() {
                self.in_chat_find_current = 0;
            }
            self.highlighted_message_id = self
                .in_chat_find_matches
                .get(self.in_chat_find_current)
                .map(|m| m.message_id);
        }
    }

    /// Refreshes the matches after messages were added, replaced or removed.
    ///
    /// The chosen occurrence stays chosen, also when the number of matches before it changed.
    fn refresh_in_chat_find_matches(&mut self) {
        if !self.in_chat_find_open || self.in_chat_find_query.trim().is_empty() {
            return;
        }
        let chosen = self.current_in_chat_find_match();
        self.recompute_in_chat_find_matches();
        if let Some(chosen) = chosen
            && let Some(ix) = self.in_chat_find_matches.iter().position(|m| {
                m.message_id == chosen.message_id
                    && m.field == chosen.field
                    && m.start == chosen.start
            })
        {
            self.in_chat_find_current = ix;
            self.highlighted_message_id = Some(chosen.message_id);
        }
    }

    /// Adds the matches in text that was just appended to the message in row `row_ix`.
    ///
    /// Runs for every streamed delta, so it reads only the new text and the few characters
    /// before it in which a match can begin, not the chat or the whole reply.
    fn extend_in_chat_find_matches(
        &mut self,
        row_ix: usize,
        message_id: MessageId,
        reasoning_added: usize,
        content_added: usize,
    ) {
        if !self.in_chat_find_open {
            return;
        }
        let query = self.in_chat_find_query.trim();
        let lower_needle = lowercase_find_needle(query);
        if lower_needle.is_empty() {
            return;
        }
        // Lowercasing can shorten a character, so assume the longest UTF-8 form of each.
        let longest_match = lower_needle.chars().count() * 4;

        for (field, added) in [
            (InChatFindField::Reasoning, reasoning_added),
            (InChatFindField::Content, content_added),
        ] {
            let Some(msg) = self.active_tree.as_ref().and_then(|t| t.get(message_id)) else {
                return;
            };
            let text = match field {
                InChatFindField::Reasoning => msg.reasoning.as_deref().unwrap_or_default(),
                InChatFindField::Content => &msg.content,
            };
            if added == 0 {
                continue;
            }

            let own = self
                .in_chat_find_matches_by_message
                .get(&message_id)
                .cloned()
                .unwrap_or_else(|| {
                    let at = self
                        .in_chat_find_matches
                        .partition_point(|m| m.row_ix < row_ix);
                    at..at
                });
            // Reasoning comes before content.
            let insert_at = match field {
                InChatFindField::Reasoning => {
                    own.start
                        + self.in_chat_find_matches[own.clone()]
                            .iter()
                            .filter(|m| m.field == field)
                            .count()
                }
                InChatFindField::Content => own.end,
            };
            // Matches do not overlap, so the next one starts after the last one found.
            let last_end = self.in_chat_find_matches[own.start..insert_at]
                .last()
                .filter(|m| m.field == field)
                .map_or(0, |m| m.end);
            let mut from = text
                .len()
                .saturating_sub(added)
                .saturating_sub(longest_match);
            while !text.is_char_boundary(from) {
                from -= 1;
            }
            let from = from.max(last_end);

            let mut found = Vec::new();
            find_case_insensitive_ranges_with_needle(
                &text[from..],
                query,
                &lower_needle,
                &mut String::new(),
                |range| {
                    found.push(InChatFindMatch {
                        row_ix,
                        message_id,
                        field,
                        start: from + range.start,
                        end: from + range.end,
                    });
                },
            );
            if found.is_empty() {
                continue;
            }

            let count = found.len();
            if self.in_chat_find_matches.is_empty() {
                self.in_chat_find_current = 0;
                self.highlighted_message_id = Some(message_id);
            } else if insert_at <= self.in_chat_find_current {
                self.in_chat_find_current += count;
            }
            for (id, range) in &mut self.in_chat_find_matches_by_message {
                if *id != message_id && range.start >= insert_at {
                    range.start += count;
                    range.end += count;
                }
            }
            self.in_chat_find_matches_by_message
                .insert(message_id, own.start..own.end + count);
            if let Err(at) = self.in_chat_find_matched_rows.binary_search(&row_ix) {
                self.in_chat_find_matched_rows.insert(at, row_ix);
            }
            self.in_chat_find_matches
                .splice(insert_at..insert_at, found);
        }
    }

    /// Returns the currently active In-Chat Find occurrence, if any.
    #[must_use]
    pub fn current_in_chat_find_match(&self) -> Option<InChatFindMatch> {
        self.in_chat_find_matches
            .get(self.in_chat_find_current)
            .copied()
    }

    /// Returns `(global_match_index, byte_range)` for every In-Chat Find occurrence
    /// inside `msg_id`'s specified text `field`, in ascending byte order.
    ///
    /// Uses the `MessageId -> Range<usize>` index for O(1) lookup on non-matching rows
    /// and O(matches in this message) on matching rows.
    #[must_use]
    pub fn in_chat_find_matches_for_message(
        &self,
        msg_id: MessageId,
        field: InChatFindField,
    ) -> Vec<(usize, Range<usize>)> {
        let Some(range) = self.in_chat_find_matches_by_message.get(&msg_id).cloned() else {
            return Vec::new();
        };
        let Some(slice) = self.in_chat_find_matches.get(range.clone()) else {
            return Vec::new();
        };
        slice
            .iter()
            .enumerate()
            .filter(|(_, m)| m.field == field)
            .map(|(offset, m)| (range.start + offset, m.byte_range()))
            .collect()
    }

    /// Computes live estimated tokens for the composer draft plus all attached files/images.
    #[must_use]
    pub fn composer_token_estimate(&self, draft_text: &str) -> usize {
        self.next_turn_estimate(draft_text).draft_readout_tokens
    }

    fn image_token_rule(&self) -> ImageTokenRule {
        // The engine leaves pictures out of requests to such a model.
        if self.active_model_vision_support() == Some(false) {
            return ImageTokenRule::Flat(0);
        }
        let model = self.composer_model();
        ImageTokenRule::for_model(model.provider, &model.model_id)
    }

    /// Records the size of an image that the UI itself created, such as a pasted one.
    pub(crate) fn record_image_size(&mut self, id: AttachmentId, size: ImageSize) {
        self.context_gauge.apply(TokenMeasurement::Images {
            sizes: vec![(id, size)],
        });
    }

    /// Display name of an MCP server, falling back to its id. The id is added
    /// when another server has the same name.
    #[must_use]
    pub fn mcp_server_name(&self, server_id: &str) -> String {
        let Some(name) = self
            .mcp_servers
            .iter()
            .find(|(cfg, _)| cfg.id == server_id)
            .map(|(cfg, _)| cfg.name.as_str())
            .filter(|name| !name.trim().is_empty())
        else {
            return server_id.to_owned();
        };
        let is_shared = self
            .mcp_servers
            .iter()
            .any(|(cfg, _)| cfg.id != server_id && cfg.name.trim() == name.trim());
        if is_shared {
            format!("{name} ({server_id})")
        } else {
            name.to_owned()
        }
    }

    /// Why prompt or resource lists of a server are missing or outdated, one line
    /// per list, or `None` when all of them loaded.
    #[must_use]
    pub fn mcp_list_failure(&self, server_id: &str) -> Option<String> {
        let reasons: Vec<String> = self
            .mcp_catalog
            .list_failures
            .iter()
            .filter(|failure| failure.server_id == server_id)
            .map(|failure| format!("Could not load {}: {}", failure.list, failure.error))
            .collect();
        (!reasons.is_empty()).then(|| reasons.join("\n"))
    }

    /// Removes a pending MCP request, returning its label if this window made it.
    pub(crate) fn take_mcp_request(&mut self, id: McpRequestId) -> Option<String> {
        let idx = self.pending_mcp_requests.iter().position(|p| p.id == id)?;
        Some(self.pending_mcp_requests.remove(idx).label)
    }

    /// Adds an MCP reply to the draft that Edit & Branch set aside, if that draft
    /// asked for it. Returns the label of the request.
    pub(crate) fn add_mcp_reply_to_stashed_draft(
        &mut self,
        id: McpRequestId,
        text: Option<&str>,
        attachments: &mut Vec<Attachment>,
    ) -> Option<String> {
        let draft = self.stashed_composer_draft.as_mut()?;
        let idx = draft.pending_mcp_requests.iter().position(|p| p.id == id)?;
        let label = draft.pending_mcp_requests.remove(idx).label;
        draft.attachments.append(attachments);
        if let Some(text) = text {
            let addition = text_below_draft(&draft.text, text);
            draft.text.push_str(&addition);
        }
        Some(label)
    }

    /// MCP resources, then templates, matching a filter folded with [`fold_for_match`].
    fn mcp_mention_entries(
        &self,
        filter_key: &str,
        max_resources: usize,
        max_templates: usize,
    ) -> Vec<MentionEntry> {
        let matches = |server_id: &str, name: &str, title: Option<&str>, uri: &str| {
            [name, title.unwrap_or(""), uri]
                .iter()
                .any(|text| fold_for_match(text).contains(filter_key))
                || fold_for_match(&self.mcp_server_name(server_id)).contains(filter_key)
        };
        let resources = self
            .mcp_catalog
            .resources
            .iter()
            .filter(|r| matches(&r.server_id, &r.name, r.title.as_deref(), &r.uri))
            .take(max_resources)
            .cloned()
            .map(MentionEntry::AttachMcpResource);
        let templates = self
            .mcp_catalog
            .resource_templates
            .iter()
            .filter(|t| matches(&t.server_id, &t.name, t.title.as_deref(), &t.uri_template))
            .take(max_templates)
            .cloned()
            .map(MentionEntry::FillMcpResourceTemplate);
        resources.chain(templates).collect()
    }

    /// Computes the ordered list of entries to display in the composer `@` context
    /// mention popover for the currently active [`MentionTrigger`].
    #[must_use]
    pub fn mention_entries(&self) -> Vec<MentionEntry> {
        let Some(trigger) = self.mention_trigger.as_ref() else {
            return Vec::new();
        };
        let filter_key = fold_for_match(trigger.filter.trim());

        match trigger.category {
            None => {
                let mut entries: Vec<MentionEntry> = MentionCategory::ALL
                    .into_iter()
                    .filter(|cat| *cat != MentionCategory::Mcp || self.mcp_catalog.has_resources())
                    .filter(|cat| {
                        filter_key.is_empty()
                            || cat.keyword().contains(&filter_key)
                            || cat.description().to_ascii_lowercase().contains(&filter_key)
                    })
                    .map(MentionEntry::SelectCategory)
                    .collect();

                if !filter_key.is_empty() {
                    for file in self.indexed_files_matching(&filter_key).take(6) {
                        entries.push(MentionEntry::AttachIndexedFile(file.clone()));
                    }
                    for folder in self
                        .knowledge_folders
                        .iter()
                        .filter(|f| fold_for_match(&f.name).contains(&filter_key))
                        .take(4)
                    {
                        entries.push(MentionEntry::AttachKnowledgeFolder {
                            folder_id: folder.id.clone(),
                            name: folder.name.clone(),
                            indexed_files: folder.indexed_files,
                            enabled: self.is_knowledge_folder_active(folder),
                        });
                    }
                    entries.extend(self.mcp_mention_entries(&filter_key, 4, 2));
                }
                entries
            }
            Some(MentionCategory::File) => {
                let mut entries: Vec<MentionEntry> = self
                    .indexed_files_matching(&filter_key)
                    .take(8)
                    .cloned()
                    .map(MentionEntry::AttachIndexedFile)
                    .collect();
                entries.push(MentionEntry::BrowseFile);
                entries
            }
            Some(MentionCategory::Folder) => {
                let mut entries: Vec<MentionEntry> = self
                    .knowledge_folders
                    .iter()
                    .filter(|f| {
                        filter_key.is_empty()
                            || fold_for_match(&f.name).contains(&filter_key)
                            || fold_for_match(&f.path).contains(&filter_key)
                    })
                    .take(8)
                    .map(|f| MentionEntry::AttachKnowledgeFolder {
                        folder_id: f.id.clone(),
                        name: f.name.clone(),
                        indexed_files: f.indexed_files,
                        enabled: self.is_knowledge_folder_active(f),
                    })
                    .collect();
                entries.push(MentionEntry::AddLocalFolder);
                entries
            }
            Some(MentionCategory::Knowledge) => self
                .knowledge_preview_hits
                .iter()
                .take(8)
                .cloned()
                .map(MentionEntry::AttachKnowledgePassage)
                .collect(),
            Some(MentionCategory::Url) => {
                let raw = trigger.filter.trim();
                let url = if raw.is_empty() {
                    String::new()
                } else if raw.starts_with("http://") || raw.starts_with("https://") {
                    raw.to_owned()
                } else {
                    format!("https://{raw}")
                };
                vec![MentionEntry::FetchUrl(url)]
            }
            Some(MentionCategory::Mcp) => self.mcp_mention_entries(&filter_key, 6, 4),
        }
    }

    /// Iterates indexed files whose relative path or folder name contains `filter_key`,
    /// which must already be folded with [`fold_for_match`]. An empty key matches every file.
    fn indexed_files_matching<'a>(
        &'a self,
        filter_key: &'a str,
    ) -> impl Iterator<Item = &'a IndexedFileEntry> {
        self.indexed_files
            .iter()
            .zip(&self.indexed_file_match_keys)
            .filter(move |(_, keys)| {
                keys.relative_path.contains(filter_key) || keys.folder_name.contains(filter_key)
            })
            .map(|(file, _)| file)
    }

    /// Cycles the model assigned to an Arena column through the loaded model catalog.
    pub fn cycle_arena_column_model(&mut self, col_idx: usize) {
        if self.models.is_empty() {
            return;
        }
        let Some(session) = &self.arena_session else {
            return;
        };
        let Some(col) = session.columns.get(col_idx) else {
            return;
        };
        let current_idx = self
            .models
            .iter()
            .position(|m| m.id == col.model_id && m.provider_kind == col.provider_kind)
            .unwrap_or(0);
        let next = &self.models[(current_idx + 1) % self.models.len()];
        let (provider, model_id) = (next.provider_kind, next.id.clone());
        let provider_id = self.picked_provider_id(None, provider, &model_id);
        let Some(col) = self
            .arena_session
            .as_mut()
            .and_then(|session| session.columns.get_mut(col_idx))
        else {
            return;
        };
        col.provider_id = provider_id;
        col.provider_kind = provider;
        col.model_id = model_id;
        self.mark_arena_column_model_dirty(col_idx);
    }

    /// Returns the active base prose font size in pixels (`12.0..=18.0`).
    #[must_use]
    pub fn ui_font_size_px(&self) -> f32 {
        (14.0 * self.ui_font_scale).clamp(12.0, 18.0)
    }

    /// Sets the UI font size in pixels (`12.0..=18.0`) and updates `ui_font_scale`.
    pub fn set_ui_font_px(&mut self, px_size: f32) {
        self.ui_font_scale = px_size.clamp(12.0, 18.0) / 14.0;
    }

    /// Sets the global UI zoom factor (`0.85..=1.40`, i.e. `85%`–`140%`).
    pub fn set_ui_font_scale(&mut self, scale: f32) {
        self.ui_font_scale = crate::theme::clamp_ui_font_scale(scale);
    }

    /// Steps the global UI zoom factor by `delta` (typically `±0.05`), snapping to the
    /// nearest `5%` increment and clamping to `0.85..=1.40`.
    pub fn step_ui_font_scale(&mut self, delta: f32) {
        let stepped = ((self.ui_font_scale + delta) * 20.0).round() / 20.0;
        self.set_ui_font_scale(stepped);
    }

    /// Selects a Usage & Cost reporting period and switches `cost_summary` to
    /// the latest real database summary cached for that period (or empty until
    /// the backend responds). The caller requests the period from the engine.
    pub fn select_cost_period(&mut self, period: CostPeriod) {
        self.cost_period = period;
        self.usage_failures.remove(&period);
        self.awaited_usage_period = Some(period);
        self.cost_summary = self
            .cost_summaries
            .get(&period)
            .cloned()
            .unwrap_or_default();
    }

    /// Returns the selected period if the Usage & Cost page is open without its chart and
    /// nobody has asked for it yet, and marks it as requested. Every window has its own
    /// period, and the engine sends only those that were asked for.
    pub(crate) fn take_missing_usage_period(&mut self) -> Option<CostPeriod> {
        let period = self.cost_period;
        let is_missing = self.mode == AppMode::Settings
            && self.settings_tab == SettingsTab::UsageCost
            && !self.usage_charts.contains_key(&period)
            && !self.usage_failures.contains(&period)
            && self.awaited_usage_period != Some(period);
        is_missing.then(|| {
            self.awaited_usage_period = Some(period);
            period
        })
    }

    /// Returns the real database cost summary for the currently selected period
    /// (`7d`, `30d`, `Month`, or `All`), with zero fabricated scaling.
    #[must_use]
    pub fn displayed_cost_summary(&self) -> CostSummary {
        self.cost_summaries
            .get(&self.cost_period)
            .cloned()
            .unwrap_or_else(|| self.cost_summary.clone())
    }

    /// Lists the tools of one MCP server with their approval setting, by name.
    ///
    /// Includes tools with a grant that are not offered right now (the server is
    /// off or disconnected), so that every saved grant can be revoked.
    #[must_use]
    pub fn mcp_tool_permissions(&self, server_id: &str) -> Vec<McpToolPermission> {
        let mut tools: Vec<McpToolPermission> = self
            .mcp_tools
            .iter()
            .filter(|tool| tool.server_id == server_id)
            .map(|tool| {
                let key = tool.scoped_key();
                McpToolPermission {
                    name: tool.name.clone(),
                    title: tool.display_title().map(str::to_owned),
                    hints: tool
                        .annotations
                        .as_ref()
                        .map(McpToolAnnotations::hints)
                        .unwrap_or_default(),
                    definition: Some(tool.approval_binding()),
                    always_allowed: self.always_allow_tools.contains(&key),
                    is_revocation_unsaved: self.unsaved_always_allow_revocations.contains(&key),
                }
            })
            .collect();
        for key in self
            .always_allow_tools
            .iter()
            .chain(&self.unsaved_always_allow_revocations)
        {
            if let Some((granted_id, tool_name)) = parse_scoped_tool_key(key)
                && granted_id == server_id
                && !tools.iter().any(|tool| tool.name == tool_name)
            {
                tools.push(McpToolPermission {
                    name: tool_name.to_owned(),
                    title: None,
                    hints: Vec::new(),
                    definition: None,
                    always_allowed: self.always_allow_tools.contains(key),
                    is_revocation_unsaved: self.unsaved_always_allow_revocations.contains(key),
                });
            }
        }
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        tools
    }

    /// Returns the ratings per model for the currently selected period, or `None`
    /// until the backend responds.
    #[must_use]
    pub fn displayed_ratings(&self) -> Option<&[ModelRatings]> {
        self.rating_summaries
            .get(&self.cost_period)
            .map(Vec::as_slice)
    }

    /// Returns the rating of `reply` if that reply is loaded in this window.
    #[must_use]
    pub fn rating(&self, reply: RatedReply) -> Option<&ReplyRating> {
        match reply {
            RatedReply::Message {
                conversation_id,
                message_id,
            } => self
                .active_tree
                .as_ref()
                .filter(|tree| tree.conversation().id == conversation_id)?
                .rating(message_id),
            RatedReply::ArenaColumn {
                session_id,
                column_index,
            } => self
                .arena_session
                .as_ref()
                .filter(|session| session.id == session_id)?
                .ratings
                .get(&column_index),
        }
    }

    /// Whether `reply` is part of the chat branch or Arena run that this window shows.
    #[must_use]
    pub(crate) fn shows_reply(&self, reply: RatedReply) -> bool {
        match reply {
            RatedReply::Message {
                conversation_id,
                message_id,
            } => {
                self.mode == AppMode::Chat
                    && self
                        .active_tree
                        .as_ref()
                        .is_some_and(|tree| tree.conversation().id == conversation_id)
                    && self.active_row_index(message_id).is_some()
            }
            RatedReply::ArenaColumn {
                session_id,
                column_index,
            } => {
                self.mode == AppMode::Arena
                    && self.arena_session.as_ref().is_some_and(|session| {
                        session.id == session_id && column_index < session.columns.len()
                    })
            }
        }
    }

    /// Row index of a rated chat reply on the open branch.
    pub(crate) fn rated_row(&self, reply: RatedReply) -> Option<usize> {
        match reply {
            RatedReply::Message { message_id, .. } => self.active_row_index(message_id),
            RatedReply::ArenaColumn { .. } => None,
        }
    }

    /// Returns the calendar-month ("This month") spend summary for the sidebar
    /// meter, independent of the Settings period selector.
    #[must_use]
    pub fn monthly_cost_summary(&self) -> &CostSummary {
        &self.monthly_cost_summary
    }

    /// Returns the first knowledge folder used by the open conversation, if any.
    #[must_use]
    pub fn active_knowledge_folder(&self) -> Option<&KnowledgeFolder> {
        self.active_knowledge_folders().next()
    }

    /// Knowledge folders used by the open conversation.
    pub fn active_knowledge_folders(&self) -> impl Iterator<Item = &KnowledgeFolder> {
        self.knowledge_folders
            .iter()
            .filter(|f| self.is_knowledge_folder_active(f))
    }

    /// Folder overrides of the open conversation, or of the blank new chat.
    #[must_use]
    pub fn current_knowledge_overrides(&self) -> Option<&HashMap<String, bool>> {
        match self.active_conversation_id() {
            Some(id) => self.conversation_knowledge_overrides.get(&id),
            None => Some(&self.draft_knowledge_overrides),
        }
        .filter(|overrides| !overrides.is_empty())
    }

    /// Whether the open conversation uses `folder`: its own override if it has
    /// one, otherwise the folder's default.
    #[must_use]
    pub fn is_knowledge_folder_active(&self, folder: &KnowledgeFolder) -> bool {
        self.current_knowledge_overrides()
            .and_then(|overrides| overrides.get(&folder.id).copied())
            .unwrap_or(folder.enabled)
    }

    /// Whether the next turn in the open conversation should retrieve knowledge.
    #[must_use]
    pub fn uses_knowledge(&self) -> bool {
        self.knowledge_rag_enabled && self.active_knowledge_folder().is_some()
    }

    /// Turns a folder on or off for the open conversation only and returns the
    /// command that persists it. In a blank new chat the choice is kept as a draft
    /// and persisted once the conversation exists, so there is no command yet.
    #[must_use]
    pub fn set_knowledge_folder_active(
        &mut self,
        folder_id: &str,
        enabled: bool,
    ) -> Option<AppCommand> {
        let default_enabled = self
            .knowledge_folders
            .iter()
            .find(|f| f.id == folder_id)?
            .enabled;
        let conversation_id = self.active_conversation_id();
        let overrides = match conversation_id {
            Some(id) => self.conversation_knowledge_overrides.entry(id).or_default(),
            None => &mut self.draft_knowledge_overrides,
        };
        // Only turning a folder on can mean "follow the default again". Turning it
        // off is always stored: the default shown here may not be saved yet, and
        // following an older default could search a folder the user turned off.
        let follows_default = enabled && default_enabled;
        let choice = (!follows_default).then_some(enabled);
        match choice {
            Some(enabled) => overrides.insert(folder_id.to_owned(), enabled),
            None => overrides.remove(folder_id),
        };
        conversation_id.map(
            |conversation_id| AppCommand::SetConversationKnowledgeFolder {
                conversation_id,
                folder_id: folder_id.to_owned(),
                enabled: choice,
            },
        )
    }

    /// Returns the name to show and announce for each knowledge folder, in list order.
    ///
    /// Folder names default to the last path component, so `work/notes` and `personal/notes` are
    /// both called "notes". Those are told apart as "notes (work)" and "notes (personal)".
    #[must_use]
    pub fn distinct_knowledge_folder_names(&self) -> Vec<String> {
        let items: Vec<_> = self
            .knowledge_folders
            .iter()
            .map(|folder| (folder.name.as_str(), folder.path.as_str()))
            .collect();
        distinct_names(&items)
    }

    /// Returns the name to show and announce for each MCP server, in list order.
    ///
    /// Servers have no path, so those that share a name are numbered, such as "Memory (2)".
    #[must_use]
    pub fn distinct_mcp_server_names(&self) -> Vec<String> {
        let items: Vec<_> = self
            .mcp_servers
            .iter()
            .map(|(config, _)| (config.name.as_str(), ""))
            .collect();
        distinct_names(&items)
    }

    /// Takes over the theme settings of `preferences`.
    pub fn load_theme_choice(&mut self, preferences: &AppPreferences) {
        self.active_theme_name = preferences.active_theme_name.clone();
        self.is_dark = preferences.is_dark;
        self.theme_follows_system = preferences.theme_follows_system;
        self.system_light_theme = preferences.system_light_theme.clone();
        self.system_dark_theme = preferences.system_dark_theme.clone();
        self.sync_theme_with_system();
    }

    /// While following the system, makes the theme for its current appearance the active one.
    pub fn sync_theme_with_system(&mut self) {
        if !self.theme_follows_system {
            return;
        }
        self.is_dark = self.system_is_dark;
        self.active_theme_name = if self.system_is_dark {
            self.system_dark_theme.clone()
        } else {
            self.system_light_theme.clone()
        };
    }

    /// Snapshots current workspace settings into a sanitized [`AppPreferences`] ready for persistence.
    #[must_use]
    pub fn to_preferences(&self) -> AppPreferences {
        let mut always_allow: Vec<String> = self
            .always_allow_tools
            .iter()
            .filter(|k| parse_scoped_tool_key(k).is_some())
            .cloned()
            .collect();
        always_allow.sort();

        let chat_settings = self
            .default_chat_settings
            .clone()
            .filter(|_| self.saved_chat_settings.as_ref() == Some(&self.chat_settings()))
            .unwrap_or_else(|| self.chat_settings());
        let mut prefs = AppPreferences {
            language: self.language,
            send_mode: self.send_mode,
            active_theme_name: self.active_theme_name.clone(),
            is_dark: self.is_dark,
            theme_follows_system: self.theme_follows_system,
            system_light_theme: self.system_light_theme.clone(),
            system_dark_theme: self.system_dark_theme.clone(),
            ui_font_scale: self.ui_font_scale,
            prose_size_px: self.prose_size_px,
            code_size_px: self.code_size_px,
            line_height: self.line_height,
            compact_density: self.compact_density,
            show_perf_chip: self.show_perf_chip,
            show_timestamps: self.show_timestamps,
            sidebar_collapsed: self.sidebar_collapsed,
            // Making room for the artifact pane is not the user's choice.
            inspector_collapsed: self.inspector_collapsed
                && !self.artifact_pane.restore_inspector_on_close,
            artifact_pane_open: self.artifact_pane.open,
            artifact_pane_width_px: self.artifact_pane.width_px,
            reduced_motion: self.reduced_motion,
            always_visible_focus_rings: self.always_visible_focus_rings,
            monthly_budget_usd: self.monthly_budget_usd,
            budget_warning_pct: self.budget_warning_pct,
            response_header_timeout_secs: self.response_header_timeout_secs,
            ollama: self.ollama.clone(),
            confirm_over_budget_send: self.confirm_over_budget_send,
            // Owned by the engine, which keeps its own copy when saving.
            provider_prices: self.provider_prices.clone(),
            auto_title_mode: self.auto_title_mode,
            notification_duration: self.notification_duration,
            system_notifications: self.system_notifications,
            knowledge_rag_enabled: self.knowledge_rag_enabled,
            global_quick_ask_shortcut: self.global_quick_ask_shortcut.clone(),
            keep_in_tray: self.keep_in_tray,
            restore_last_conversation: self.restore_last_conversation,
            knowledge_embeddings: self.knowledge_embeddings.clone(),
            web_search: self.web_search.clone(),
            voice: self.voice.clone(),
            always_allow_tools: always_allow,
            // Owned by the engine, which fills in its own copy when saving.
            always_allow_schema_fingerprints: BTreeMap::new(),
            active_provider_id: chat_settings.provider_id,
            active_provider_id_is_exact: chat_settings.provider_id_is_exact,
            active_model_was_picked: chat_settings.model_was_picked,
            active_scanned_url: chat_settings.scanned_url,
            active_provider: chat_settings.provider,
            active_model_id: chat_settings.model_id,
            active_model_is_stand_in: chat_settings.is_stand_in,
            model_params: chat_settings.params,
        };
        prefs.sanitize();
        prefs
    }

    /// The Ollama card that the active model runs on, if Ollama is active.
    #[must_use]
    pub fn active_ollama_card(&self) -> Option<&ProviderConfig> {
        self.ollama_card_of(&self.window_model())
    }

    fn ollama_card_of(&self, model: &ModelSelection) -> Option<&ProviderConfig> {
        if model.provider != ProviderKind::Ollama {
            return None;
        }
        let id = self.request_card_id(model)?;
        self.providers.iter().find(|card| card.id == id)
    }

    /// Whether the active model runs on an Ollama server of the user, where its context
    /// size and residency can be chosen.
    #[must_use]
    pub fn active_model_host(&self) -> ModelHost {
        self.model_host_of(&self.window_model())
    }

    fn model_host_of(&self, model: &ModelSelection) -> ModelHost {
        let base_url = self
            .ollama_card_of(model)
            .map_or("", |card| card.base_url.as_str());
        ModelHost::of(model.provider, base_url, &model.model_id)
    }

    /// Context window of the model that the composer sends to, in tokens.
    ///
    /// For Ollama, the list of the card itself holds the best known size. A card without
    /// one shows the size that the user chose, because that is what the next request
    /// sends. The shared list may describe a model of the same name on another server.
    #[must_use]
    pub fn active_context_window(&self) -> usize {
        self.context_window_of(&self.composer_model())
    }

    fn context_window_of(&self, model: &ModelSelection) -> usize {
        if model.provider != ProviderKind::Ollama {
            return self
                .model_info(model.provider, &model.model_id)
                .map_or(200_000, |m| m.context_window as usize);
        }
        let listed_window = |models: &[ModelInfo]| {
            models
                .iter()
                .find(|m| m.provider_kind == ProviderKind::Ollama && m.id == model.model_id)
                .map(|m| m.context_window)
        };
        let card = self.ollama_card_of(model).map(|card| card.id);
        let settings = card
            .and_then(|id| self.ollama.get(&id))
            .copied()
            .unwrap_or_default();
        let host = self.model_host_of(model);
        let unlisted = ServedContext::default();
        let window = card
            .and_then(|id| listed_window(self.models_by_provider_id.get(&id)?))
            .or_else(|| unlisted.requested(host, settings))
            .or_else(|| listed_window(&self.models))
            .unwrap_or_else(|| unlisted.window(host, settings));
        window as usize
    }

    /// Returns whether this window still shows defaults because the engine has not sent it
    /// the stored preferences yet.
    #[must_use]
    pub const fn awaits_stored_preferences(&self) -> bool {
        self.multi_window_scoped && !self.preferences_hydrated
    }

    /// Builds the command that saves the preferences after the user changed one of them.
    ///
    /// Only what changed since they were last loaded or saved here is saved. Values that
    /// another window or a sync wrote in the meantime stay as they are.
    pub fn save_preferences_command(&mut self) -> AppCommand {
        if !self.awaits_stored_preferences() {
            let preferences = self.preferences_to_save();
            let base = std::mem::replace(&mut self.preferences_base, preferences.clone());
            return AppCommand::SavePreferences {
                preferences,
                base: Some(Box::new(base)),
            };
        }
        let preferences = self.to_preferences();
        let states = &mut self.preference_states_before_hydration;
        if states.is_empty() {
            // A new window starts with the language of the app instead of the default one.
            states.push(AppPreferences {
                language: self.language_at_start,
                ..Self::default().to_preferences()
            });
        }
        // The same change made again adds no step, but the earlier steps are sent again.
        if states.last() != Some(&preferences) {
            states.push(preferences);
        }
        AppCommand::SavePreferenceChanges {
            states: states.clone(),
        }
    }

    fn apply_dictation_status(
        &mut self,
        session_id: VoiceSessionId,
        status: DictationStatus,
        effect: &mut CoreEventEffect,
    ) {
        let Some(session) = self
            .dictation
            .as_mut()
            .filter(|session| session.session_id == session_id)
        else {
            return;
        };
        match status {
            DictationStatus::Recording => session.phase = DictationPhase::Recording,
            DictationStatus::Transcribing => session.phase = DictationPhase::Transcribing,
            DictationStatus::Interrupted { reason } => {
                session.phase = DictationPhase::Interrupted;
                if !session.discarded {
                    self.push_notification(
                        NotificationLevel::Warning,
                        "Recording kept",
                        format!(
                            "{reason} What you said so far is kept: press the microphone button to transcribe it, or Esc to discard it."
                        ),
                    );
                }
            }
            DictationStatus::Completed { text } => {
                if !session.discarded {
                    effect.insert_dictation = Some(text);
                }
                self.dictation = None;
            }
            DictationStatus::Cancelled => self.dictation = None,
            DictationStatus::Failed { error } => {
                self.dictation = None;
                self.push_notification(NotificationLevel::Error, "Dictation failed", error);
            }
        }
    }

    fn apply_read_aloud_status(
        &mut self,
        session_id: VoiceSessionId,
        message_id: MessageId,
        status: ReadAloudStatus,
    ) {
        let is_current = self
            .read_aloud
            .is_some_and(|reading| reading.session_id == session_id);
        match status {
            // Session ids are time-ordered, so a late event of a replaced session
            // cannot take over from the one started after it.
            ReadAloudStatus::Speaking => {
                if self
                    .read_aloud
                    .is_none_or(|reading| reading.session_id <= session_id)
                {
                    self.read_aloud = Some(ReadAloudSession {
                        session_id,
                        message_id,
                    });
                }
            }
            ReadAloudStatus::Finished if is_current => self.read_aloud = None,
            ReadAloudStatus::Failed { error } if is_current => {
                self.read_aloud = None;
                self.push_notification(NotificationLevel::Error, "Could not read aloud", error);
            }
            ReadAloudStatus::Finished | ReadAloudStatus::Failed { .. } => {}
        }
    }

    /// Latest finished response with text on the active branch.
    #[must_use]
    pub fn last_readable_response(&self) -> Option<MessageId> {
        let tree = self.active_tree.as_ref()?;
        (0..self.active_message_count())
            .rev()
            .filter_map(|row| self.active_path_node(row))
            .filter_map(|node| tree.get(node.message_id))
            .find(|message| {
                message.role == Role::Assistant
                    && message.status != MessageStatus::Streaming
                    && !message.content.trim().is_empty()
            })
            .map(|message| message.id)
    }

    /// Returns [`Self::to_preferences`] to be saved now.
    ///
    /// A model or parameter chosen in this window since the last save becomes the default for
    /// new windows. Without such a choice, the default stays what another window made it.
    pub fn preferences_to_save(&mut self) -> AppPreferences {
        let preferences = self.to_preferences();
        let own = self.chat_settings();
        if self.saved_chat_settings.as_ref() != Some(&own) {
            self.default_chat_settings = Some(own.clone());
            self.saved_chat_settings = Some(own);
        }
        preferences
    }

    /// Computes the live next-turn [`ContextWindowBudget`] across the active thread's
    /// instructions ([`Self::next_turn_instructions`], which include those of its folder),
    /// the `O(1)` cached active conversation path token sum, staged draft attachments,
    /// current composer `draft_text`, MCP tool definitions, and knowledge passages, measured
    /// against the context window minus the output the request reserves, or against the
    /// largest prompt the provider accepts when that is less.
    ///
    /// Repeated calls with unchanged inputs return the previous result.
    #[must_use]
    pub fn next_turn_context_budget(&self, draft_text: &str) -> ContextWindowBudget {
        self.next_turn_estimate(draft_text).budget
    }

    /// Every token count that the composer and the inspector show for the next request.
    pub(crate) fn next_turn_estimate(&self, draft_text: &str) -> Arc<NextTurnEstimate> {
        let system_prompt = self.next_turn_instructions().system_prompt();
        let model = self.composer_model();
        let info = self.model_info(model.provider, &model.model_id);
        self.ensure_active_path_cache();
        let path_cache = self.active_path_cache.borrow();

        self.context_gauge.estimate(&NextRequest {
            conversation_id: path_cache.conversation_id,
            path_rows: &path_cache.row_index_by_id,
            provider: model.provider,
            model_id: &model.model_id,
            context_window: self.context_window_of(&model),
            reserved_output_tokens: reserved_output_tokens(
                model.provider,
                &model.model_id,
                self.model_params.max_tokens,
                info.map_or(0, |m| m.max_output_tokens),
            ),
            system_prompt: system_prompt.as_deref(),
            history_text_tokens: path_cache.history_tokens,
            history_images: &path_cache.history_images,
            draft_text,
            draft_attachments: &self.composer_attachments,
            // The engine looks nothing up while no folder of the conversation has indexed text.
            uses_knowledge: self.knowledge_rag_enabled
                && self
                    .active_knowledge_folders()
                    .any(|folder| folder.chunk_count > 0),
            offers_tools: self.model_params.tools_enabled && !self.active_model_lacks_tools(),
            image_rule: self.image_token_rule(),
        })
    }

    /// Estimates the USD cost for the next turn given `estimated_input_tokens` and the
    /// composer model's configured `max_tokens` (falling back to 1024 output tokens).
    #[must_use]
    pub fn estimated_next_turn_cost_usd(&self, estimated_input_tokens: usize) -> Option<f64> {
        let max_out = self.model_params.max_tokens.unwrap_or(1024);
        let model = self.composer_model();
        let pricing = self.request_pricing(model.provider_id, model.provider, &model.model_id);
        match pricing {
            Some(pricing) => pricing.cost_usd(
                &TokenUsage {
                    input_tokens: u64::try_from(estimated_input_tokens).unwrap_or(u64::MAX),
                    output_tokens: u64::from(max_out),
                    ..TokenUsage::default()
                },
                1,
            ),
            None => estimate_turn_cost_usd(
                model.provider,
                &model.model_id,
                estimated_input_tokens,
                max_out,
            ),
        }
    }

    /// Estimates the USD cost of sending `draft`: the price of one picture when it asks for
    /// one, else [`estimated_next_turn_cost_usd`](Self::estimated_next_turn_cost_usd).
    /// `None` means that the price is unknown.
    #[must_use]
    pub fn draft_cost_usd(&self, draft: &str, estimated_input_tokens: usize) -> Option<f64> {
        if self.draft_makes_image(draft) {
            let (_, provider, model_id) = self.draft_image_target(draft)?;
            return next_image_price_usd(provider, &model_id);
        }
        self.estimated_next_turn_cost_usd(estimated_input_tokens)
    }

    /// Evaluates the current calendar month's spend against `monthly_budget_usd`
    /// and `budget_warning_pct`.
    #[must_use]
    pub fn monthly_spend_status(&self) -> SpendStatus {
        self.monthly_spend_status_with(0.0)
    }

    /// [`monthly_spend_status`](Self::monthly_spend_status) after spending `next_usd` more.
    #[must_use]
    pub fn monthly_spend_status_with(&self, next_usd: f64) -> SpendStatus {
        if self.monthly_budget_usd <= 0.0 || !self.monthly_budget_usd.is_finite() {
            return SpendStatus::Ok;
        }
        let warning_ratio = (self.budget_warning_pct / 100.0).clamp(0.01, 1.0);
        let guardrail = SpendGuardrail::from_budget_ratio(self.monthly_budget_usd, warning_ratio);
        guardrail
            .evaluate(
                SpendScope::Monthly,
                self.monthly_cost_summary().total_cost_usd,
                next_usd,
            )
            .status
    }

    /// Single budget gate for every action that calls a model: returns `true` when it must
    /// wait for the user's confirmation. Requests that are known to be free pass.
    #[must_use]
    pub fn requires_over_budget_confirm(&self, may_cost_money: bool) -> bool {
        self.requires_over_budget_confirm_for(may_cost_money, 0.0)
    }

    /// [`Self::requires_over_budget_confirm`] for a request with a known price, such as one
    /// picture.
    pub(crate) fn requires_over_budget_confirm_for(
        &self,
        may_cost_money: bool,
        next_usd: f64,
    ) -> bool {
        may_cost_money
            && self.confirm_over_budget_send
            && self.monthly_spend_status_with(next_usd) == SpendStatus::HardLimitReached
    }

    /// The reply that a continue command extends. It is continued with its own model.
    fn continued_reply(&self, command: &AppCommand) -> Option<&Message> {
        let AppCommand::ContinueReply {
            assistant_message_id,
            ..
        } = command
        else {
            return None;
        };
        self.active_tree.as_ref()?.get(*assistant_message_id)
    }

    /// Returns the provider that the engine will call for a conversation command.
    pub(crate) fn billed_provider(&self, command: &AppCommand) -> ProviderKind {
        // A picture is made again by its own model.
        if let AppCommand::Regenerate { provider, .. } = command {
            return *provider;
        }
        self.continued_reply(command)
            .and_then(|reply| reply.provider_id)
            .unwrap_or(self.active_provider)
    }

    /// Returns the model that the engine will call, and bill, for a conversation command.
    fn billed_model_id<'a>(&'a self, command: &'a AppCommand) -> Option<&'a str> {
        match command {
            AppCommand::ContinueReply { .. } => self
                .continued_reply(command)
                .and_then(|reply| reply.model_id.as_deref()),
            AppCommand::RegenerateTitle {
                provider, model_id, ..
            } => Some(self.auto_title_mode.title_model_id(*provider, model_id)),
            AppCommand::SendMessage { model_id, .. }
            | AppCommand::Regenerate { model_id, .. }
            | AppCommand::CompactBranch { model_id, .. } => Some(model_id),
            _ => None,
        }
    }

    /// Whether the request of a conversation command is not known to be free.
    pub(crate) fn may_cost_money(&self, command: &AppCommand) -> bool {
        let provider_id = match command {
            AppCommand::ContinueReply { provider_id, .. }
            | AppCommand::Regenerate { provider_id, .. }
            | AppCommand::RegenerateTitle { provider_id, .. }
            | AppCommand::SendMessage { provider_id, .. }
            | AppCommand::CompactBranch { provider_id, .. } => *provider_id,
            _ => self.active_provider_id,
        };
        let model_id = self
            .billed_model_id(command)
            .unwrap_or(&self.active_model_id);
        !self.is_free_request(provider_id, self.billed_provider(command), model_id)
    }

    /// The known price of the picture that `command` makes again. Zero for every other request
    /// and for an unknown price, as in the composer.
    pub(crate) fn regenerated_picture_usd(&self, command: &AppCommand) -> f64 {
        match command {
            AppCommand::Regenerate {
                provider, model_id, ..
            } if self.is_image_model(*provider, model_id) => {
                next_image_price_usd(*provider, model_id).unwrap_or(0.0)
            }
            _ => 0.0,
        }
    }

    /// Whether `command` has to wait for the over-budget confirmation.
    pub(crate) fn command_requires_over_budget_confirm(&self, command: &AppCommand) -> bool {
        self.requires_over_budget_confirm_for(
            self.may_cost_money(command),
            self.regenerated_picture_usd(command),
        )
    }

    /// Holds `command`, just built from the current state, until the user confirms it.
    /// Only one over-budget question is open at a time, so this replaces any other.
    pub fn hold_paid_command(
        &mut self,
        action: PaidAction,
        conversation_id: ConversationId,
        command: AppCommand,
    ) {
        self.clear_over_budget_confirms();
        self.pending_paid_command = Some(PendingPaidCommand {
            action,
            conversation_id,
            active_leaf: self
                .active_tree
                .as_ref()
                .and_then(|tree| tree.conversation().active_leaf),
            provider_id: self.active_provider_id,
            provider: self.active_provider,
            model_id: self.active_model_id.clone(),
            params: self.model_params.clone(),
            use_knowledge: self.uses_knowledge(),
            billed_model_id: self.billed_model_id(&command).map(str::to_owned),
            command,
        });
    }

    /// Returns the command that is waiting for the over-budget confirmation, if any.
    ///
    /// This is the one way to ask whether a command is held. A command whose conversation,
    /// branch, model or parameters are no longer the active ones, or that no longer needs a
    /// confirmation, does not count: it must not be shown or confirmed, and
    /// [`Self::drop_stale_over_budget_confirms`] removes it.
    #[must_use]
    pub fn active_pending_paid_command(&self) -> Option<&PendingPaidCommand> {
        let conversation = self.active_tree.as_ref()?.conversation();
        self.pending_paid_command.as_ref().filter(|pending| {
            pending.conversation_id == conversation.id
                && pending.active_leaf == conversation.active_leaf
                && pending.provider_id == self.active_provider_id
                && pending.provider == self.active_provider
                && pending.model_id == self.active_model_id
                && pending.params == self.model_params
                && pending.use_knowledge == self.uses_knowledge()
                && pending.billed_model_id.as_deref() == self.billed_model_id(&pending.command)
                && self.command_requires_over_budget_confirm(&pending.command)
        })
    }

    /// Drops every over-budget question that no longer applies.
    ///
    /// Once the budget is raised, no question is needed: drafts stay in their inputs, ready to
    /// be sent. A held command is also dropped when it no longer matches the active model, chat
    /// or branch. The user is told, and can start the action again with what is on screen now.
    pub fn drop_stale_over_budget_confirms(&mut self) {
        if !self.requires_over_budget_confirm_for(true, self.held_draft_cost_usd) {
            self.pending_over_budget_confirm = false;
        }
        if !self.requires_over_budget_confirm(true) {
            self.pending_arena_over_budget_confirm = false;
            self.pending_arena_retry_column = None;
            self.quick_ask.pending_over_budget_confirm = None;
        }
        if self.active_pending_paid_command().is_some() {
            return;
        }
        if let Some(pending) = self.pending_paid_command.take() {
            self.push_notification(
                NotificationLevel::Info,
                pending.action.dropped_title(),
                "The model, settings, budget, chat or branch changed before you confirmed. Nothing was sent.",
            );
        }
    }

    /// Drops every request that is waiting for an over-budget confirmation.
    pub fn clear_over_budget_confirms(&mut self) {
        self.pending_over_budget_confirm = false;
        self.pending_arena_over_budget_confirm = false;
        self.pending_arena_retry_column = None;
        self.pending_arena_leave = None;
        self.pending_paid_command = None;
        self.quick_ask.pending_over_budget_confirm = None;
    }

    /// Counts the requests of this month that the spend meter and the budget leave out,
    /// because their cost is unknown.
    #[must_use]
    pub fn monthly_unknown_costs(&self) -> u64 {
        self.monthly_cost_summary().unpriced_requests
    }

    /// Returns a human-readable budget health label (`"healthy"`, `"warning"`, or `"critical"`).
    #[must_use]
    pub const fn budget_status_label(status: BudgetStatus) -> &'static str {
        match status {
            BudgetStatus::Healthy => "healthy",
            BudgetStatus::Warning => "warning",
            BudgetStatus::Critical => "critical",
        }
    }

    /// Returns `true` when `cfg` is ready for requests (local or has an API key configured).
    ///
    /// Multiple `OpenAiCompatible` provider instances track key configuration independently
    /// by [`ProviderId`] via `configured_provider_ids`.
    #[must_use]
    pub fn is_provider_configured(&self, cfg: &ProviderConfig) -> bool {
        if cfg.kind.is_local() {
            return true;
        }
        if self.configured_provider_ids.contains(&cfg.id) {
            return true;
        }
        // `configured_keys` is per kind, so it says nothing about a provider with a key of its own.
        Self::uses_default_key_slot(cfg) && self.configured_keys.contains(&cfg.kind)
    }

    /// Whether the key of `cfg` is the one that stands for its whole [`ProviderKind`].
    pub(crate) fn uses_default_key_slot(cfg: &ProviderConfig) -> bool {
        cfg.kind != ProviderKind::OpenAiCompatible
            && cfg.keychain_account == cfg.kind.default_keychain_account()
    }

    /// Returns `true` when an `OpenAiCompatible` provider has a non-empty endpoint `base_url`
    /// and can therefore be called without an API key (matching `shale-providers` where
    /// `needs_key = false` for `OpenAiCompatible`, e.g., mock-server, vLLM, llama-server, LocalAI).
    #[must_use]
    fn is_openai_compatible_endpoint_ready(cfg: &ProviderConfig) -> bool {
        cfg.kind == ProviderKind::OpenAiCompatible && !cfg.base_url.trim().is_empty()
    }

    /// Returns `true` when `(provider_id, provider)` is configured and reachable for requests.
    ///
    /// Local providers require an online runtime probe; `OpenAiCompatible` endpoints are ready
    /// with either a stored API key or a configured non-empty `base_url`; cloud providers
    /// require a configured API key.
    #[must_use]
    pub fn is_provider_ready(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
    ) -> bool {
        let provider_id = provider_id.filter(|id| *id != ProviderId::UNRESOLVED);
        let card = provider_id.and_then(|id| self.providers.iter().find(|c| c.id == id));
        if provider.is_local() {
            return card.map_or_else(
                || self.is_local_provider_online(provider),
                |card| self.is_local_card_online(card),
            );
        }
        if let Some(pid) = provider_id {
            if let Some(cfg) = card {
                return self.is_provider_configured(cfg)
                    || Self::is_openai_compatible_endpoint_ready(cfg);
            }
            return self.configured_provider_ids.contains(&pid)
                || (provider != ProviderKind::OpenAiCompatible
                    && self.configured_keys.contains(&provider));
        }
        if provider == ProviderKind::OpenAiCompatible {
            return self.providers.iter().any(|c| {
                c.kind == provider
                    && (self.is_provider_configured(c)
                        || Self::is_openai_compatible_endpoint_ready(c))
            }) || self
                .discovered_runtimes
                .iter()
                .any(|r| r.online && r.kind == ProviderKind::OpenAiCompatible);
        }
        self.configured_keys.contains(&provider)
            || self
                .providers
                .iter()
                .any(|c| c.kind == provider && self.is_provider_configured(c))
    }

    /// Returns `true` when the currently selected Quick Ask cloud provider has no API key configured.
    #[must_use]
    pub fn is_quick_ask_provider_missing_key(&self) -> bool {
        // An undecided card is reported as such when the user sends.
        !self.quick_ask.provider.is_local()
            && self.quick_ask.provider_id != Some(ProviderId::UNRESOLVED)
            && !self.is_provider_ready(self.quick_ask.provider_id, self.quick_ask.provider)
    }

    /// Clears a stale missing-key Quick Ask error once the selected provider is ready.
    fn clear_stale_quick_ask_missing_key_error(&mut self) {
        if !self.quick_ask.is_streaming
            && !self.is_quick_ask_provider_missing_key()
            && self
                .quick_ask
                .error
                .as_deref()
                .is_some_and(is_missing_key_error)
        {
            self.quick_ask.error = None;
        }
    }

    /// The shortcut to show wherever the interface tells the user how to open Quick Ask.
    #[must_use]
    pub fn quick_ask_shortcut_label(&self) -> String {
        match self.global_hotkey_status.state {
            GlobalHotkeyState::Active => self.global_hotkey_status.shortcut.clone(),
            // No system-wide shortcut works, but the one inside Shale does.
            GlobalHotkeyState::Degraded | GlobalHotkeyState::PermissionDenied => {
                format_global_shortcut_display(DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT)
            }
            GlobalHotkeyState::Inactive | GlobalHotkeyState::Error => {
                format_global_shortcut_display(if self.saved_shortcut_problem().is_some() {
                    DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT
                } else {
                    &self.global_quick_ask_shortcut
                })
            }
        }
    }

    /// Quick Ask rows for the shortcut lists. The shortcut inside Shale does not
    /// change with the system-wide one, so it gets its own row when they differ.
    #[must_use]
    pub fn quick_ask_shortcut_rows(&self) -> Vec<(&'static str, String)> {
        let configured = self.quick_ask_shortcut_label();
        let in_app = format_global_shortcut_display(DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT);
        let mut rows = vec![("Quick Ask Spotlight", configured)];
        if rows[0].1 != in_app {
            rows.push(("Quick Ask (inside Shale)", in_app));
        }
        rows
    }

    /// Why the saved global shortcut is not used, if the rules refuse it.
    #[must_use]
    pub fn saved_shortcut_problem(&self) -> Option<String> {
        validate_global_shortcut_input(&self.global_quick_ask_shortcut).err()
    }

    /// Returns the display label for the currently selected Quick Ask provider.
    #[must_use]
    pub fn quick_ask_provider_label(&self) -> String {
        if let Some(pid) = self.quick_ask.provider_id
            && let Some(cfg) = self.providers.iter().find(|c| c.id == pid)
        {
            return cfg.display_name.clone();
        }
        self.quick_ask.provider.display_name().to_owned()
    }

    /// Returns a compact display label for the currently selected Quick Ask model.
    #[must_use]
    pub fn quick_ask_model_short_name(&self) -> String {
        if let Some(pid) = self.quick_ask.provider_id
            && let Some(list) = self.models_by_provider_id.get(&pid)
            && let Some(model) = list.iter().find(|m| m.id == self.quick_ask.model_id)
        {
            return model.display_name.clone();
        }
        self.models
            .iter()
            .find(|m| m.id == self.quick_ask.model_id && m.provider_kind == self.quick_ask.provider)
            .or_else(|| self.models.iter().find(|m| m.id == self.quick_ask.model_id))
            .map_or_else(
                || short_model_label(&self.quick_ask.model_id),
                |m| m.display_name.clone(),
            )
    }

    /// [`Self::matching_provider_id`] of the active selection.
    #[must_use]
    fn matching_active_provider_id(&self) -> Option<ProviderId> {
        self.matching_provider_id(&self.active_selection())
    }

    /// Returns the selection's provider ID only when its configured [`ProviderKind`] matches
    /// the selected one.
    #[must_use]
    fn matching_provider_id(&self, selection: &ChatSelection) -> Option<ProviderId> {
        let pid = selection.provider_id?;
        match self.providers.iter().find(|c| c.id == pid) {
            Some(cfg) if cfg.kind == selection.provider => Some(pid),
            Some(_) => None,
            None => Some(pid),
        }
    }

    /// Returns the configured provider instance to use for another request to the
    /// model that wrote a message. Messages record only the provider kind, so the
    /// active selection wins when it is the same model, then the one card that the model can
    /// belong to. `None` means that this is unclear.
    #[must_use]
    pub fn provider_id_for_model(&self, kind: ProviderKind, model_id: &str) -> Option<ProviderId> {
        let active = (self.active_provider == kind)
            .then(|| self.matching_active_provider_id())
            .flatten();
        if self.active_model_id == model_id && active.is_some() {
            return active;
        }
        // Models of these kinds are the same on every card. Other cards are different servers.
        let is_hosted_kind = !kind.is_local() && kind != ProviderKind::OpenAiCompatible;
        // The message does not name its card, so it must not become a named request to a hosted one.
        self.card_for_unnamed_model(kind, model_id)
            .map(|card| card.id)
            .or(active.filter(|_| is_hosted_kind))
    }

    /// Returns the first configured/reachable chat `(provider_id, provider, model_id)` in the workspace.
    #[must_use]
    pub fn first_configured_model_selection(
        &self,
    ) -> Option<(Option<ProviderId>, ProviderKind, String)> {
        if let Some(selection) = self.first_ready_selection(|_| true) {
            return Some(selection);
        }
        for &kind in &self.configured_keys {
            if let Some(model) = self
                .models
                .iter()
                .find(|m| m.provider_kind == kind && !m.supports_image_output)
            {
                let pid = self.card_for_model(kind, &model.id).map(|c| c.id);
                return Some((pid, kind, model.id.clone()));
            }
        }
        None
    }

    /// Resolves the default `(provider_id, provider, model_id)` for Quick Ask:
    /// the active model, or the first configured provider if the active model is the untouched
    /// default of a new installation and its provider is not ready.
    ///
    /// Quick Ask never replaces a chosen provider with another one, with or without a key. Without
    /// a key, it says so.
    #[must_use]
    pub fn resolve_quick_ask_default_model(&self) -> (Option<ProviderId>, ProviderKind, String) {
        let active_pid = self.matching_active_provider_id();
        if self.active_model_id.trim().is_empty() {
            return self.first_configured_model_selection().unwrap_or((
                None,
                self.active_provider,
                DEFAULT_MODEL_ID.into(),
            ));
        }
        // A provider that was chosen or may be private never gives way, see there.
        let stand_in = if self.must_keep_chat_provider() {
            None
        } else {
            self.quick_ask_stand_in()
        };
        stand_in.unwrap_or_else(|| {
            // Quick Ask shows text only, so an image model gives way to a text model of the same
            // provider, never to another provider.
            let is_text_model = |m: &&ModelInfo| {
                m.provider_kind == self.active_provider && !m.supports_image_output
            };
            let text_model = self
                .is_image_model(self.active_provider, &self.active_model_id)
                .then(|| {
                    active_pid
                        .and_then(|id| self.models_by_provider_id.get(&id))
                        .and_then(|models| models.iter().find(is_text_model))
                        .or_else(|| {
                            (self.active_provider != ProviderKind::OpenAiCompatible)
                                .then(|| self.models.iter().find(is_text_model))
                                .flatten()
                        })
                })
                .flatten()
                .map(|model| model.id.clone());
            (
                active_pid,
                self.active_provider,
                text_model.unwrap_or_else(|| self.active_model_id.clone()),
            )
        })
    }

    /// Synchronizes Quick Ask's target model to the resolved default unless the user
    /// explicitly chose a model inside Quick Ask, and clears any stale missing-key error
    /// once the active Quick Ask provider is ready.
    pub fn sync_quick_ask_model(&mut self) {
        if !self.quick_ask.custom_model_selected || self.quick_ask.model_id.trim().is_empty() {
            // The model of an open folder chat belongs to that chat and is not used.
            let (provider_id, provider, model_id) = if self.is_folder_preset_chat() {
                self.with_default_selection(|state| state.resolve_quick_ask_default_model())
            } else {
                self.resolve_quick_ask_default_model()
            };
            self.quick_ask.provider_id = provider_id;
            self.quick_ask.provider = provider;
            self.quick_ask.model_id = model_id;
        }
        self.clear_stale_quick_ask_missing_key_error();
        self.clear_quick_ask_loading_message();
    }

    /// Explicitly selects a model inside Quick Ask and closes its inline picker. Changes no
    /// model until everything is loaded.
    pub fn select_quick_ask_model(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: impl Into<String>,
    ) {
        self.quick_ask.model_picker_open = false;
        if !self.is_everything_loaded() {
            return;
        }
        let model_id: String = model_id.into();
        self.quick_ask.provider_id = self.picked_provider_id(provider_id, provider, &model_id);
        self.quick_ask.provider = provider;
        self.quick_ask.model_id = model_id;
        self.quick_ask.custom_model_selected = true;
    }

    /// Returns the ordered list of selectable models for Quick Ask's inline model picker,
    /// placing configured/reachable providers ahead of unconfigured ones.
    #[must_use]
    pub fn quick_ask_model_options(&self) -> Vec<QuickAskModelOption> {
        let mut ready = Vec::new();
        let mut unready = Vec::new();
        let mut seen: HashSet<(Option<ProviderId>, ProviderKind, String)> = HashSet::new();
        let mut seen_kind_model: HashSet<(ProviderKind, String)> = HashSet::new();

        for cfg in &self.providers {
            if let Some(list) = self.models_by_provider_id.get(&cfg.id) {
                let is_configured = self.is_provider_ready(Some(cfg.id), cfg.kind);
                for model in list.iter().filter(|m| !m.supports_image_output) {
                    let key = (Some(cfg.id), cfg.kind, model.id.clone());
                    if !seen.insert(key) {
                        continue;
                    }
                    seen_kind_model.insert((cfg.kind, model.id.clone()));
                    let option = QuickAskModelOption {
                        provider_id: Some(cfg.id),
                        provider: cfg.kind,
                        provider_label: cfg.display_name.clone(),
                        model_id: model.id.clone(),
                        display_name: model.display_name.clone(),
                        is_configured,
                    };
                    if is_configured {
                        ready.push(option);
                    } else {
                        unready.push(option);
                    }
                }
            }
        }

        for model in self.models.iter().filter(|m| !m.supports_image_output) {
            if seen_kind_model.contains(&(model.provider_kind, model.id.clone())) {
                continue;
            }
            let cards = self.cards_offering_model(model.provider_kind, &model.id);
            let cards: Vec<Option<&ProviderConfig>> = if cards.is_empty() {
                vec![None]
            } else {
                cards.into_iter().map(Some).collect()
            };
            for card in cards {
                let provider_id = card.map(|c| c.id);
                let is_configured = self.is_provider_ready(provider_id, model.provider_kind);
                let key = (provider_id, model.provider_kind, model.id.clone());
                if !seen.insert(key) {
                    continue;
                }
                let option = QuickAskModelOption {
                    provider_id,
                    provider: model.provider_kind,
                    provider_label: card.map_or_else(
                        || model.provider_kind.display_name().to_owned(),
                        |c| c.display_name.clone(),
                    ),
                    model_id: model.id.clone(),
                    display_name: model.display_name.clone(),
                    is_configured,
                };
                if is_configured {
                    ready.push(option);
                } else {
                    unready.push(option);
                }
            }
        }

        ready.extend(unready);
        ready
    }

    /// Returns a human-readable readiness status label for a provider in the model picker.
    #[must_use]
    pub fn provider_readiness_label(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
    ) -> &'static str {
        let is_ready = self.is_provider_ready(provider_id, provider);
        let provider_id = provider_id.filter(|id| *id != ProviderId::UNRESOLVED);
        if provider.is_local() {
            let is_hosted = self
                .providers
                .iter()
                .any(|c| Some(c.id) == provider_id && c.endpoint_class() == EndpointClass::Hosted);
            if is_hosted {
                if is_ready {
                    "Hosted · Models loaded"
                } else {
                    "Hosted · Not checked"
                }
            } else if is_ready {
                "Local · Online"
            } else {
                "Local · Offline"
            }
        } else if provider == ProviderKind::OpenAiCompatible
            && provider_id.is_none()
            && self
                .discovered_runtimes
                .iter()
                .any(|r| r.online && r.kind == ProviderKind::OpenAiCompatible)
        {
            "Local · Online"
        } else if is_ready {
            "Configured"
        } else {
            "No key"
        }
    }

    /// Builds the provider-grouped list of selectable models for the filterable model picker.
    ///
    /// This copies the whole catalogue. Read [`Self::model_picker_catalog`] instead, which keeps
    /// the result until its inputs change.
    ///
    /// Configured / online-local provider groups appear before unconfigured / offline ones,
    /// and all models belonging to the same provider stay contiguous under one group header.
    #[must_use]
    pub fn model_picker_options(&self) -> Vec<ModelPickerOption> {
        let mut groups: Vec<(bool, Vec<ModelPickerOption>)> = Vec::new();
        let mut group_indices: HashMap<(Option<ProviderId>, ProviderKind, String), usize> =
            HashMap::new();
        let mut seen: HashSet<(Option<ProviderId>, ProviderKind, String)> = HashSet::new();
        let mut seen_kind_model: HashSet<(ProviderKind, String)> = HashSet::new();

        let mut push_option =
            |provider_id: Option<ProviderId>,
             provider: ProviderKind,
             provider_label: String,
             model_id: String,
             display_name: String,
             supports_image_output: bool,
             supports_vision: Option<bool>,
             skip_if_seen_kind: bool,
             readiness_override: Option<(bool, &'static str)>| {
                if skip_if_seen_kind && seen_kind_model.contains(&(provider, model_id.clone())) {
                    return;
                }
                let key = (provider_id, provider, model_id.clone());
                if !seen.insert(key) {
                    return;
                }
                seen_kind_model.insert((provider, model_id.clone()));
                let (is_configured, status_label) = readiness_override.unwrap_or_else(|| {
                    (
                        self.is_provider_ready(provider_id, provider),
                        self.provider_readiness_label(provider_id, provider),
                    )
                });
                let group_key = (provider_id, provider, provider_label.clone());
                let group_idx = if let Some(&idx) = group_indices.get(&group_key) {
                    idx
                } else {
                    let idx = groups.len();
                    group_indices.insert(group_key, idx);
                    groups.push((is_configured, Vec::new()));
                    idx
                };
                if let Some((_, items)) = groups.get_mut(group_idx) {
                    items.push(ModelPickerOption {
                        provider_id,
                        provider,
                        provider_label,
                        model_id,
                        display_name,
                        is_configured,
                        status_label,
                        supports_image_output,
                        supports_vision,
                    });
                }
            };

        for cfg in &self.providers {
            if let Some(list) = self.models_by_provider_id.get(&cfg.id) {
                for model in list {
                    push_option(
                        Some(cfg.id),
                        cfg.kind,
                        cfg.display_name.clone(),
                        model.id.clone(),
                        model.display_name.clone(),
                        model.supports_image_output,
                        model.supports_vision,
                        false,
                        None,
                    );
                }
            }
            if cfg.kind.is_local()
                && let Some(runtime) = self.online_runtime_of_card(cfg)
            {
                for model in &runtime.models {
                    push_option(
                        Some(cfg.id),
                        cfg.kind,
                        cfg.display_name.clone(),
                        model.id.clone(),
                        model.display_name.clone(),
                        model.supports_image_output,
                        model.supports_vision,
                        false,
                        Some((true, "Local · Online")),
                    );
                }
            }
            if cfg.kind != ProviderKind::OpenAiCompatible {
                // Another card of this kind must not hide the built-in models of this one.
                let has_own_list = self.models_by_provider_id.contains_key(&cfg.id);
                for model in self.models.iter().filter(|m| {
                    m.provider_kind == cfg.kind && !self.is_model_of_another_server(cfg, &m.id)
                }) {
                    push_option(
                        Some(cfg.id),
                        cfg.kind,
                        cfg.display_name.clone(),
                        model.id.clone(),
                        model.display_name.clone(),
                        model.supports_image_output,
                        model.supports_vision,
                        has_own_list,
                        None,
                    );
                }
            }
        }

        for runtime in self.discovered_runtimes.iter().filter(|r| r.online) {
            let matched_cfg = self.card_of_runtime(runtime);
            let provider_id = matched_cfg.map(|c| c.id);
            let provider_label = matched_cfg
                .map_or_else(|| runtime.display_name.clone(), |c| c.display_name.clone());
            for model in &runtime.models {
                push_option(
                    provider_id,
                    runtime.kind,
                    provider_label.clone(),
                    model.id.clone(),
                    model.display_name.clone(),
                    model.supports_image_output,
                    model.supports_vision,
                    true,
                    Some((true, "Local · Online")),
                );
            }
        }

        // Only models that the cards above did not offer are left. Skip the rest before looking
        // for a card, because catalogs can hold hundreds of models.
        let listed: HashSet<(ProviderKind, &str)> = self
            .providers
            .iter()
            .filter_map(|cfg| Some((cfg.kind, self.models_by_provider_id.get(&cfg.id)?)))
            .flat_map(|(kind, list)| list.iter().map(move |m| (kind, m.id.as_str())))
            .collect();
        for model in &self.models {
            if listed.contains(&(model.provider_kind, model.id.as_str())) {
                continue;
            }
            let matched_cfg = self.card_for_model(model.provider_kind, &model.id);
            let provider_id = matched_cfg.map(|c| c.id);
            let provider_label = matched_cfg.map_or_else(
                || model.provider_kind.display_name().to_owned(),
                |c| c.display_name.clone(),
            );
            push_option(
                provider_id,
                model.provider_kind,
                provider_label,
                model.id.clone(),
                model.display_name.clone(),
                model.supports_image_output,
                model.supports_vision,
                true,
                None,
            );
        }

        let mut ready_out = Vec::new();
        let mut unready_out = Vec::new();
        for (is_ready, items) in groups {
            if is_ready {
                ready_out.extend(items);
            } else {
                unready_out.extend(items);
            }
        }
        ready_out.extend(unready_out);
        ready_out
    }

    /// Returns copies of the models matching `query`. [`Self::model_picker_matches`] copies nothing.
    #[must_use]
    pub fn filtered_model_picker_options(&self, query: &str) -> Vec<ModelPickerOption> {
        self.model_picker_matches(query).iter().cloned().collect()
    }

    /// Returns the models that may fill an Arena column the user did not choose.
    ///
    /// Models without a usable card are left out, because their column would be refused.
    fn arena_default_options(&self) -> Vec<ModelPickerOption> {
        let catalog = self.model_picker_catalog();
        catalog
            .options()
            .iter()
            .filter(|opt| {
                // While everything is loading, no card can be ruled out. Nothing is sent then.
                matches!(
                    self.request_provider_id(opt.provider_id, opt.provider, &opt.model_id),
                    Ok(_) | Err(ProviderChoiceError::StillLoading)
                )
            })
            .cloned()
            .collect()
    }

    /// Builds default Arena comparison targets from providers with configured keys
    /// or online local runtimes, falling back to `MIN_ARENA_COLUMNS` catalog models
    /// when no provider is configured yet.
    #[must_use]
    pub fn default_arena_targets(&self) -> Vec<ArenaTarget> {
        let params = self.inherited_arena_params();
        let options = self.arena_default_options();
        // Image models can be picked for a column but are never a default opponent.
        let chat_options = || options.iter().filter(|opt| !opt.supports_image_output);
        let ready: Vec<&ModelPickerOption> =
            chat_options().filter(|opt| opt.is_configured).collect();

        let mut targets: Vec<ArenaTarget> = Vec::new();
        let mut used_providers: HashSet<(Option<ProviderId>, ProviderKind, &str)> = HashSet::new();
        let mut used_models: HashSet<(Option<ProviderId>, ProviderKind, String)> = HashSet::new();

        // Pass 1: pick one model from each distinct configured/online provider (up to MAX_ARENA_COLUMNS).
        for opt in &ready {
            if targets.len() >= MAX_ARENA_COLUMNS {
                break;
            }
            if used_providers.insert((opt.provider_id, opt.provider, opt.provider_label.as_str())) {
                used_models.insert((opt.provider_id, opt.provider, opt.model_id.clone()));
                targets.push(ArenaTarget {
                    provider_id: opt.provider_id,
                    provider_kind: opt.provider,
                    model_id: opt.model_id.clone(),
                    params: params.clone(),
                });
            }
        }

        // Pass 2: if only 1 ready provider exists, fill up to MIN_ARENA_COLUMNS with another
        // model from ready providers so we never fire requests at unconfigured providers.
        if !ready.is_empty() && targets.len() < MIN_ARENA_COLUMNS {
            for opt in &ready {
                if targets.len() >= MIN_ARENA_COLUMNS {
                    break;
                }
                if used_models.insert((opt.provider_id, opt.provider, opt.model_id.clone())) {
                    targets.push(ArenaTarget {
                        provider_id: opt.provider_id,
                        provider_kind: opt.provider,
                        model_id: opt.model_id.clone(),
                        params: params.clone(),
                    });
                }
            }
            // If only a single ready model exists in total, duplicate it so both default slots
            // stay on the configured provider rather than targeting an unconfigured one.
            if targets.len() < MIN_ARENA_COLUMNS
                && let Some(first) = targets.first().cloned()
            {
                targets.push(first);
            }
        }

        // Pass 3: no configured/online providers yet -> pick MIN_ARENA_COLUMNS catalog models
        // starting with the active Chat model so the user has 2 selectable slots.
        if targets.is_empty() {
            // Arena belongs to no chat, so the model of an open folder chat is not used.
            let selection = self.selection_outside_chats();
            let choice = if self.is_folder_preset_chat() {
                self.card_for_request(
                    selection.provider_id,
                    selection.provider,
                    &selection.model_id,
                    selection.params.local_only,
                )
            } else {
                self.active_request_provider_id()
            };
            let is_usable = matches!(choice, Ok(_) | Err(ProviderChoiceError::StillLoading));
            if !selection.model_id.trim().is_empty() && is_usable {
                let active_pid = self.matching_provider_id(&selection).or_else(|| {
                    self.card_for_model(selection.provider, &selection.model_id)
                        .map(|c| c.id)
                });
                used_models.insert((active_pid, selection.provider, selection.model_id.clone()));
                targets.push(ArenaTarget {
                    provider_id: active_pid,
                    provider_kind: selection.provider,
                    model_id: selection.model_id,
                    params: params.clone(),
                });
            }
            for opt in chat_options() {
                if targets.len() >= MIN_ARENA_COLUMNS {
                    break;
                }
                if used_models.insert((opt.provider_id, opt.provider, opt.model_id.clone())) {
                    targets.push(ArenaTarget {
                        provider_id: opt.provider_id,
                        provider_kind: opt.provider,
                        model_id: opt.model_id.clone(),
                        params: params.clone(),
                    });
                }
            }
            while targets.len() < MIN_ARENA_COLUMNS {
                let (provider_kind, model_id) = if targets.is_empty() {
                    (ProviderKind::Anthropic, DEFAULT_MODEL_ID)
                } else {
                    (ProviderKind::OpenAi, DEFAULT_OPENAI_MODEL_ID)
                };
                targets.push(ArenaTarget {
                    provider_id: None,
                    provider_kind,
                    model_id: model_id.into(),
                    params: params.clone(),
                });
            }
        }

        targets
    }

    /// Synchronizes default pre-session Arena slots from configured providers and online local
    /// runtimes unless the user has explicitly customized Arena slots.
    pub fn sync_default_arena_slots(&mut self) {
        if self.arena_slots_customized || self.arena_session.is_some() {
            return;
        }
        let targets = self.default_arena_targets();
        // An all-local comparison keeps its prompt private. Do not add a hosted column to it
        // because a key was added or a server stopped. The user can add one.
        let gains_hosted_column = !self.arena_slots.is_empty()
            && self.arena_slots.iter().all(|t| self.is_local_target(t))
            && !targets.iter().all(|t| self.is_local_target(t));
        if !(self.providers_loaded && gains_hosted_column) {
            self.arena_slots = targets;
        }
    }

    /// Picks the default Arena slots afresh, for the first time provider keys are known.
    fn reset_default_arena_slots(&mut self) {
        if !self.arena_slots_customized && self.arena_session.is_none() {
            self.arena_slots = self.default_arena_targets();
        }
    }

    /// Returns the parameters that Quick Ask uses, and an Arena column without its own override:
    /// those of this window, falling back to the active preset's system prompt when none is set.
    /// An open chat has its own prompt, also if that is empty.
    #[must_use]
    pub fn inherited_arena_params(&self) -> ModelParams {
        let is_set = |prompt: &String| !prompt.trim().is_empty();
        let selection = self.selection_outside_chats();
        let mut params = selection.params;
        params.system_prompt = params.system_prompt.filter(is_set);
        let has_own_prompt = self.workspace_selection.is_some() && !self.is_folder_preset_chat();
        if params.system_prompt.is_none() && !has_own_prompt {
            params.system_prompt = selection
                .preset_id
                .and_then(|id| self.preset(id))
                .map(|preset| preset.system_prompt.clone())
                .filter(is_set);
        }
        params
    }

    /// Returns what a column without its own override runs with on `target`.
    ///
    /// A run that continues a chat uses the parameters of that chat. Otherwise a hosted column
    /// gets no prompt that must stay on this computer or the local network.
    fn inherited_params_for(&self, target: &ArenaTarget) -> ModelParams {
        if let Some(point) = &self.arena_branch_point {
            return self.arena_branch_params(point);
        }
        let mut params = self.inherited_arena_params();
        if params.local_only && !self.is_local_target(target) {
            params.local_only = false;
            params.system_prompt = None;
        }
        params
    }

    /// Returns column `idx`'s own parameters, or `None` when it inherits the chat parameters.
    #[must_use]
    pub fn arena_param_override(&self, idx: usize) -> Option<&ModelParams> {
        self.arena_param_overrides.get(idx)?.as_ref()
    }

    /// Overrides column `idx`'s parameters for the next run, or restores inheritance with `None`.
    ///
    /// Returns `false` for an unknown column or while an Arena session is streaming.
    pub fn set_arena_param_override(&mut self, idx: usize, params: Option<ModelParams>) -> bool {
        if self.is_arena_streaming() {
            return false;
        }
        let slots = self.resolved_arena_targets();
        if idx >= slots.len() {
            return false;
        }
        self.arena_slots = slots;
        // Default slots are rebuilt when providers change, which would move the override to a
        // different model.
        self.arena_slots_customized = true;
        if self.arena_param_overrides.len() <= idx {
            self.arena_param_overrides.resize(idx + 1, None);
        }
        self.arena_param_overrides[idx] = params;
        true
    }

    /// Overrides every column whose recorded parameters differ from the inherited ones, so that
    /// running `session` again reproduces it.
    fn pin_arena_params_from_session(&mut self, session: &ArenaSession) {
        let overrides = session
            .columns
            .iter()
            .map(|col| {
                let inherited = self.inherited_params_for(&ArenaTarget {
                    provider_id: col.provider_id,
                    provider_kind: col.provider_kind,
                    model_id: col.model_id.clone(),
                    params: ModelParams::default(),
                });
                (col.params != inherited).then(|| col.params.clone())
            })
            .collect();
        self.arena_param_overrides = overrides;
        self.arena_overrides_are_from_a_chat = session.context.is_some();
    }

    /// Makes the next Arena runs start without a chat, or with the chat of `point`. Parameters
    /// that a past run had from its chat go with that chat.
    pub(crate) fn change_arena_branch_point(&mut self, point: Option<ArenaBranchPoint>) {
        self.arena_branch_point = point;
        if std::mem::take(&mut self.arena_overrides_are_from_a_chat) {
            self.arena_param_overrides.clear();
        }
    }

    /// Shows a past Arena session and makes its models and parameters the next run's columns.
    ///
    /// A run that continued a conversation will continue it from the same message again.
    fn reopen_arena_session(
        &mut self,
        session: ArenaSession,
        context_message_count: Option<usize>,
    ) {
        self.pending_arena_over_budget_confirm = false;
        self.pending_arena_retry_column = None;
        let point = session
            .context
            .zip(context_message_count)
            .map(|(context, message_count)| ArenaBranchPoint {
                conversation_id: context.conversation_id,
                leaf_id: context.leaf_id,
                title: self
                    .conversations
                    .iter()
                    .find(|c| c.id == context.conversation_id)
                    .map_or_else(|| "New chat".to_owned(), |c| c.title.clone()),
                message_count,
                // The columns bring the parameters that the chat had then.
                params: ModelParams::default(),
            });
        self.change_arena_branch_point(point);
        self.pin_arena_params_from_session(&session);
        self.arena_session = Some(session);
        self.arena_slots = self.resolved_arena_targets();
        self.arena_slots_customized = true;
        self.arena_param_editor = None;
        self.arena_history.open = false;
        self.arena_history.pending_reopen = None;
        self.invalidate_arena_text_cache();
    }

    /// Describes where column `idx`'s parameters come from and their values, for the Arena header.
    #[must_use]
    pub fn arena_params_label(&self, idx: usize, params: &ModelParams) -> String {
        let source = if self.arena_param_override(idx).is_some() {
            "Custom".to_owned()
        } else if self.system_prompt_scope_label().1 {
            "Chat settings".to_owned()
        } else {
            self.active_preset()
                .map_or_else(|| "Chat settings".to_owned(), |p| p.name.clone())
        };
        format!("{source} · {}", describe_model_params(params))
    }

    /// Returns the exact [`ArenaTarget`] list that Arena Run will dispatch.
    ///
    /// Every target carries its column override, or else the active preset's parameters and
    /// system prompt. Both are resolved here instead of being stored with the slots, so switching
    /// presets always applies to the next run.
    #[must_use]
    pub fn resolved_arena_targets(&self) -> Vec<ArenaTarget> {
        let mut targets = self.arena_models_for_next_run();
        for (idx, target) in targets.iter_mut().enumerate() {
            target.params = self
                .arena_param_override(idx)
                .cloned()
                .unwrap_or_else(|| self.inherited_params_for(target));
        }
        targets
    }

    /// Returns the provider and model of each column in the next run, without final parameters.
    fn arena_models_for_next_run(&self) -> Vec<ArenaTarget> {
        if let Some(sess) = &self.arena_session {
            return sess
                .columns
                .iter()
                .enumerate()
                .map(|(idx, col)| {
                    let matched_slot = self.arena_slots.get(idx).filter(|slot| {
                        slot.provider_kind == col.provider_kind && slot.model_id == col.model_id
                    });
                    let matched_pid = col
                        .provider_id
                        .or_else(|| matched_slot.and_then(|slot| slot.provider_id))
                        .or_else(|| {
                            self.card_for_unnamed_model(col.provider_kind, &col.model_id)
                                .map(|c| c.id)
                        });
                    ArenaTarget {
                        provider_id: matched_pid,
                        provider_kind: col.provider_kind,
                        model_id: col.model_id.clone(),
                        params: col.params.clone(),
                    }
                })
                .collect();
        }
        if !self.arena_slots.is_empty() {
            return self.arena_slots.clone();
        }
        self.default_arena_targets()
    }

    /// Picks the best next model target when adding a new Arena column.
    #[must_use]
    pub fn next_arena_model_target(&self) -> ArenaTarget {
        let current = self.resolved_arena_targets();
        let existing_providers: HashSet<(Option<ProviderId>, ProviderKind)> = current
            .iter()
            .map(|t| (t.provider_id, t.provider_kind))
            .collect();
        let existing_models: HashSet<(ProviderKind, &str)> = current
            .iter()
            .map(|t| (t.provider_kind, t.model_id.as_str()))
            .collect();

        let options = self.arena_default_options();
        let chosen = options
            .iter()
            .find(|opt| {
                opt.is_configured && !existing_providers.contains(&(opt.provider_id, opt.provider))
            })
            .or_else(|| {
                options.iter().find(|opt| {
                    opt.is_configured
                        && !existing_models.contains(&(opt.provider, opt.model_id.as_str()))
                })
            })
            .or_else(|| {
                options
                    .iter()
                    .find(|opt| !existing_models.contains(&(opt.provider, opt.model_id.as_str())))
            })
            .or_else(|| options.first());

        if let Some(opt) = chosen {
            ArenaTarget {
                provider_id: opt.provider_id,
                provider_kind: opt.provider,
                model_id: opt.model_id.clone(),
                params: self.inherited_arena_params(),
            }
        } else {
            let selection = self.selection_outside_chats();
            ArenaTarget {
                provider_id: self.matching_provider_id(&selection),
                provider_kind: selection.provider,
                model_id: selection.model_id,
                params: self.inherited_arena_params(),
            }
        }
    }

    /// Makes the next Arena runs continue the open conversation from `leaf_id`.
    ///
    /// Clears a finished comparison so its answers are not mistaken for answers in this context.
    /// Returns `false` if the message is not in the open conversation or is still streaming.
    pub fn set_arena_branch_point(&mut self, leaf_id: MessageId) -> bool {
        let Some(tree) = self.active_tree.as_ref() else {
            return false;
        };
        let path = tree.active_path(leaf_id);
        if path.is_empty() || path.iter().any(|m| m.status.is_in_progress()) {
            return false;
        }
        let point = ArenaBranchPoint {
            conversation_id: tree.conversation().id,
            leaf_id,
            title: tree.conversation().title.clone(),
            message_count: path.len(),
            params: self.model_params.clone(),
        };
        self.change_arena_branch_point(Some(point));
        if self.arena_session.is_some() && !self.is_arena_streaming() {
            self.arena_slots = self.resolved_arena_targets();
            self.arena_session = None;
            self.invalidate_arena_text_cache();
        }
        true
    }

    /// The question whether a chat that ran locally may go to hosted Arena columns, if it still
    /// fits what is on screen. `prompt` is the text in the Arena composer.
    pub(crate) fn active_arena_leave(&self, prompt: &str) -> Option<&PendingArenaLeave> {
        self.pending_arena_leave
            .as_ref()
            .filter(|pending| match &pending.command {
                AppCommand::RunArenaFromConversation {
                    conversation_id,
                    leaf_id,
                    prompt: sent,
                    ..
                } => {
                    prompt.trim() == sent
                        && pending.slots == self.arena_slots
                        && self.arena_branch_point.as_ref().is_some_and(|point| {
                            (point.conversation_id, point.leaf_id) == (*conversation_id, *leaf_id)
                        })
                }
                AppCommand::RetryArenaColumn {
                    session_id,
                    column_index,
                    ..
                } => self.arena_session.as_ref().is_some_and(|session| {
                    session.id == *session_id
                        && session
                            .columns
                            .get(*column_index)
                            .is_some_and(|col| !col.status.is_in_progress())
                }),
                _ => false,
            })
    }

    /// Text of the question in [`Self::active_arena_leave`]. It names every hosted column.
    pub(crate) fn arena_leave_question(&self, pending: &PendingArenaLeave) -> String {
        let targets: Vec<(usize, &ArenaTarget)> = match &pending.command {
            AppCommand::RunArenaFromConversation { targets, .. } => {
                targets.iter().enumerate().collect()
            }
            AppCommand::RetryArenaColumn {
                column_index,
                target,
                ..
            } => vec![(*column_index, target)],
            _ => Vec::new(),
        };
        let hosted: Vec<String> = targets
            .into_iter()
            .filter(|(index, _)| pending.columns.contains(index))
            .map(|(index, target)| {
                let card = self
                    .providers
                    .iter()
                    .find(|card| Some(card.id) == target.provider_id);
                let provider = card.map_or_else(
                    || target.provider_kind.display_name(),
                    |card| card.display_name.as_str(),
                );
                format!("column {} ({}, {provider})", index + 1, target.model_id)
            })
            .collect();
        format!(
            "This chat ran on this computer or your local network, so nothing was sent. \
             Sending it gives the whole chat to a hosted provider: {}. Send anyway?",
            hosted.join(", ")
        )
    }

    /// Parameters of the conversation that the next Arena runs continue. While it is open, a
    /// change made after "Arena from here" counts.
    pub(crate) fn arena_branch_params(&self, point: &ArenaBranchPoint) -> ModelParams {
        let is_open = self
            .active_tree
            .as_ref()
            .is_some_and(|tree| tree.conversation().id == point.conversation_id);
        if is_open {
            self.model_params.clone()
        } else {
            point.params.clone()
        }
    }

    /// Returns `true` while any column of the active Arena session is pending or streaming.
    #[must_use]
    pub fn is_arena_streaming(&self) -> bool {
        self.arena_session
            .as_ref()
            .is_some_and(|s| s.columns.iter().any(|col| col.status.is_in_progress()))
    }

    /// Appends a new comparison slot/column in Arena mode (up to [`MAX_ARENA_COLUMNS`]).
    ///
    /// Returns `false` while an Arena session is actively streaming or not everything is loaded.
    /// On a completed session, clears `arena_session` and keeps the updated `arena_slots` ready
    /// for the next Run so backend column indices are never mutated out from under a
    /// persisted session.
    pub fn add_arena_slot(&mut self) -> bool {
        if self.is_arena_streaming() || !self.is_everything_loaded() {
            return false;
        }
        let mut slots = self.resolved_arena_targets();
        if slots.len() >= MAX_ARENA_COLUMNS {
            return false;
        }
        let target = self.next_arena_model_target();
        slots.push(target);
        self.arena_slots = slots;
        self.arena_session = None;
        self.invalidate_arena_text_cache();
        self.arena_slots_customized = true;
        true
    }

    /// Removes the Arena slot/column at `idx`, enforcing at least [`MIN_ARENA_COLUMNS`] columns.
    ///
    /// Returns `false` while an Arena session is actively streaming or not everything is loaded.
    /// On a completed session, clears `arena_session` and keeps the updated `arena_slots` ready
    /// for the next Run so backend `PickArenaWinner` / stream column indices can never
    /// desynchronize.
    pub fn remove_arena_slot(&mut self, idx: usize) -> bool {
        if self.is_arena_streaming() || !self.is_everything_loaded() {
            return false;
        }
        let mut slots = self.resolved_arena_targets();
        if slots.len() <= MIN_ARENA_COLUMNS || idx >= slots.len() {
            return false;
        }
        slots.remove(idx);
        if idx < self.arena_param_overrides.len() {
            self.arena_param_overrides.remove(idx);
        }
        self.arena_param_editor = None;
        self.arena_slots = slots;
        self.arena_session = None;
        self.invalidate_arena_text_cache();
        self.arena_slots_customized = true;
        true
    }

    /// Sets the model for Arena slot/column `idx` (works both before and after running a session,
    /// but is blocked while an Arena session is actively streaming or not everything is loaded).
    pub fn set_arena_slot_model(
        &mut self,
        idx: usize,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: impl Into<String>,
    ) -> bool {
        if self.is_arena_streaming() || !self.is_everything_loaded() {
            return false;
        }
        let model_id: String = model_id.into();
        let provider_id = self.picked_provider_id(provider_id, provider, &model_id);
        let current_len = self
            .arena_session
            .as_ref()
            .map_or(self.arena_slots.len(), |s| s.columns.len());
        if idx >= current_len {
            return false;
        }
        if self.arena_slots.len() != current_len {
            self.arena_slots = self.resolved_arena_targets();
        }
        if let Some(slot) = self.arena_slots.get_mut(idx) {
            slot.provider_id = provider_id;
            slot.provider_kind = provider;
            slot.model_id = model_id.clone();
        }
        if let Some(sess) = &mut self.arena_session
            && let Some(col) = sess.columns.get_mut(idx)
        {
            col.provider_id = provider_id;
            col.provider_kind = provider;
            col.model_id = model_id;
            self.mark_arena_column_model_dirty(idx);
        }
        self.arena_slots_customized = true;
        true
    }

    /// Returns a compact display label for an Arena slot/column model.
    #[must_use]
    pub fn arena_model_short_name(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> String {
        if let Some(pid) = provider_id
            && let Some(list) = self.models_by_provider_id.get(&pid)
            && let Some(model) = list.iter().find(|m| m.id == model_id)
        {
            return model.display_name.clone();
        }
        self.models
            .iter()
            .find(|m| m.id == model_id && m.provider_kind == provider)
            .or_else(|| self.models.iter().find(|m| m.id == model_id))
            .map_or_else(|| short_model_label(model_id), |m| m.display_name.clone())
    }

    /// Returns the number of catalog models associated with a specific provider instance.
    #[must_use]
    pub fn provider_model_count(&self, cfg: &ProviderConfig) -> usize {
        if let Some(list) = self.models_by_provider_id.get(&cfg.id) {
            return list.len();
        }
        self.models
            .iter()
            .filter(|m| m.provider_kind == cfg.kind)
            .count()
    }

    /// Returns `true` when a local inference runtime of `kind` was confirmed online by a real probe.
    #[must_use]
    pub fn is_local_provider_online(&self, kind: ProviderKind) -> bool {
        if !kind.is_local() {
            return false;
        }
        if self
            .discovered_runtimes
            .iter()
            .any(|r| r.online && r.kind == kind)
        {
            return true;
        }
        kind == ProviderKind::Ollama && self.local_ollama_detected
    }

    /// Returns whether a card of a local runtime is reachable.
    ///
    /// A scan only looks at this computer. A card with another address counts as reachable once
    /// its own models were loaded.
    #[must_use]
    pub fn is_local_card_online(&self, card: &ProviderConfig) -> bool {
        if self.online_runtime_of_card(card).is_some() {
            return true;
        }
        let url = card.effective_base_url();
        if !url.contains("//localhost") && !url.contains("//127.0.0.1") {
            return self
                .models_by_provider_id
                .get(&card.id)
                .is_some_and(|list| !list.is_empty());
        }
        // Without a scan result, only the flag says that Ollama runs at its usual address.
        self.discovered_runtimes.is_empty() && self.is_local_provider_online(card.kind)
    }

    /// Returns the number of live-probed models for a local provider, or `0` when offline
    /// (never counting static fallback catalog entries as detected local models).
    #[must_use]
    pub fn local_provider_model_count(&self, cfg: &ProviderConfig) -> usize {
        if !self.is_local_card_online(cfg) {
            return 0;
        }
        if let Some(rt) = self.online_runtime_of_card(cfg) {
            return rt.models.len();
        }
        self.provider_model_count(cfg)
    }

    /// Returns `true` if a key saved for `cfg` is lost on exit, because the whole
    /// secret store is volatile or because this key could not be written to it.
    #[must_use]
    pub fn is_provider_key_session_only(&self, cfg: &ProviderConfig) -> bool {
        self.secret_store_volatile || self.session_only_provider_ids.contains(&cfg.id)
    }

    /// Formats the status badge text shown on a provider card in Settings → Providers.
    #[must_use]
    pub fn provider_status_badge(&self, cfg: &ProviderConfig) -> String {
        if cfg.kind.is_local() && cfg.endpoint_class() == EndpointClass::Hosted {
            let count = self.models_by_provider_id.get(&cfg.id).map_or(0, Vec::len);
            format!("Hosted · {}", format_model_count(count))
        } else if cfg.kind.is_local() {
            if self.is_local_card_online(cfg) {
                let live_count = self.local_provider_model_count(cfg);
                format!("Local · {}", format_model_count(live_count))
            } else {
                "Local · Not detected".to_owned()
            }
        } else if self.is_provider_configured(cfg) {
            let storage_label = if self.is_provider_key_session_only(cfg) {
                "Session only"
            } else {
                "Keychain"
            };
            format!(
                "{storage_label} · {}",
                format_model_count(self.provider_model_count(cfg))
            )
        } else {
            "Not configured".to_owned()
        }
    }

    /// Subtitle displayed under the empty chat welcome hero.
    #[must_use]
    pub fn empty_state_description(&self) -> &'static str {
        if self.secret_store_volatile {
            concat!(
                "Local-first. Any model. OS keychain unavailable — keys you enter now stay in memory for this session only (cleared on restart). ",
                late_keychain_note!()
            )
        } else {
            "Local-first. Any model. Your keys stay in the OS keychain."
        }
    }

    /// Subtitle displayed under the `Settings → Providers` page heading.
    #[must_use]
    pub fn providers_settings_subtitle(&self) -> &'static str {
        if self.secret_store_volatile {
            concat!(
                "OS keychain is unavailable — API keys you enter now are held in volatile memory for this session only (cleared on restart) and are never stored in the database. A key saved in the keychain earlier cannot be read right now, so its provider may show \"Not configured\". ",
                late_keychain_note!()
            )
        } else if self
            .providers
            .iter()
            .any(|cfg| self.is_provider_key_session_only(cfg))
        {
            "API keys are never stored in the database. Keys marked \"Session only\" are held in memory and lost on restart."
        } else {
            "API keys live exclusively in your OS keychain and are never stored in the database."
        }
    }

    /// Compact storage badge shown beside the API key label on each cloud provider card.
    #[must_use]
    pub fn provider_key_storage_label(&self, cfg: &ProviderConfig) -> &'static str {
        if self.is_provider_key_session_only(cfg) {
            "Session only"
        } else {
            "Stored in OS Keychain"
        }
    }

    /// Placeholder text shown in empty provider API key inputs.
    #[must_use]
    pub fn provider_api_key_placeholder(&self) -> &'static str {
        if self.secret_store_volatile {
            "Enter API key (session only — cleared on restart)"
        } else {
            "Enter API key (stored in OS keychain)"
        }
    }

    /// Help text shown below MCP secret key/value rows in `Settings → MCP Servers`.
    ///
    /// While the keychain is unavailable, a secret saved there earlier cannot be
    /// read, but it still exists and a blank value keeps it.
    #[must_use]
    pub fn mcp_secrets_help(&self, form: McpSecretsForm) -> &'static str {
        match (self.secret_store_volatile, form) {
            (true, McpSecretsForm::Add) => {
                concat!(
                    "OS keychain is unavailable. Values are masked and kept in volatile memory for this session only (cleared on restart); never written to SQLite. ",
                    late_keychain_note!()
                )
            }
            (true, McpSecretsForm::Edit) => {
                concat!(
                    "OS keychain is unavailable. Values you enter now are masked and kept in volatile memory for this session only (cleared on restart); never written to SQLite. A blank value keeps any secret already saved for that key, including one in the OS keychain that Shale cannot read right now. Removing a row cannot delete a secret from the OS keychain while it is unavailable. ",
                    late_keychain_note!()
                )
            }
            (true, McpSecretsForm::EditOtherTransport) => {
                concat!(
                    "Secrets saved for the previous transport are not carried over: enter each value again. OS keychain is unavailable. Values you enter now are masked and kept in volatile memory for this session only (cleared on restart); never written to SQLite. Switching the transport cannot delete a secret from the OS keychain while it is unavailable. ",
                    late_keychain_note!()
                )
            }
            (true, McpSecretsForm::EditOtherServer) => {
                concat!(
                    "Secrets saved for the previous server are not used for another one: enter each value again or remove its row. OS keychain is unavailable. Values you enter now are masked and kept in volatile memory for this session only (cleared on restart); never written to SQLite. ",
                    late_keychain_note!()
                )
            }
            (false, McpSecretsForm::EditOtherServer) => {
                "Secrets saved for the previous server are not used for another one: enter each value again or remove its row. Values are masked and stored in the OS keychain; never written to SQLite."
            }
            (false, McpSecretsForm::Add) => {
                "Values are masked and stored in the OS keychain; never written to SQLite."
            }
            (false, McpSecretsForm::Edit) => {
                "Values are masked and stored in the OS keychain; never written to SQLite. A blank value keeps any secret already saved for that key; remove a row to delete it."
            }
            (false, McpSecretsForm::EditOtherTransport) => {
                "Secrets saved for the previous transport are not carried over and are deleted when you save: enter each value again. Values are masked and stored in the OS keychain; never written to SQLite."
            }
        }
    }

    /// Placeholder text shown in MCP masked secret value inputs.
    #[must_use]
    pub fn mcp_secret_value_placeholder(&self, blank: McpBlankValue) -> &'static str {
        match (self.secret_store_volatile, blank) {
            (true, McpBlankValue::New) => "Secret value (masked, session only)",
            (false, McpBlankValue::New) => "Secret value (masked)",
            (true, McpBlankValue::KeepsSaved) => "Leave blank to keep saved secret",
            (false, McpBlankValue::KeepsSaved) => "Leave blank to keep existing secret",
            (_, McpBlankValue::NotCarriedOver) => "Enter this value again",
        }
    }

    /// Description text shown on the external MCP config import card in `Settings → MCP Servers`.
    #[must_use]
    pub fn mcp_import_description(&self) -> &'static str {
        if self.secret_store_volatile {
            concat!(
                "Import existing MCP server definitions in one click. OS keychain is unavailable — extracted API keys and env secrets are kept in volatile memory for this session only (cleared on restart). A key for a provider that Shale already has is not imported while the keychain is unavailable. ",
                late_keychain_note!()
            )
        } else {
            "Import existing MCP server definitions in one click. Extracted API keys and env secrets are isolated in the OS keychain."
        }
    }

    /// Description text shown on the external IDE/app config import card in `Settings → Data & Portability`.
    #[must_use]
    pub fn data_external_config_description(&self) -> &'static str {
        if self.secret_store_volatile {
            concat!(
                "Import MCP servers and provider definitions from existing AI tools. OS keychain is unavailable — extracted secrets stay in volatile memory for this session only (cleared on restart). A key for a provider that Shale already has is not imported while the keychain is unavailable. ",
                late_keychain_note!()
            )
        } else {
            "Import MCP servers and provider definitions from existing AI tools. Extracted secrets are stored in the OS keychain."
        }
    }
}

/// What the MCP add/edit form does with the secrets it shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpSecretsForm {
    /// Adds a new server.
    Add,
    /// Edits a server without changing between Stdio and HTTP.
    Edit,
    /// Edits a server and changes between Stdio and HTTP. Environment variables
    /// and headers are stored separately, so no saved value is kept.
    EditOtherTransport,
    /// Edits a server and changes its address, command or package. Saved values
    /// are not sent to another recipient, so they have to be entered again.
    EditOtherServer,
}

/// What saving a blank value in an MCP secret row means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpBlankValue {
    /// The row was added in this form, so there is nothing to keep.
    New,
    /// The secret already saved for that key is kept.
    KeepsSaved,
    /// The row came from a saved server, but its secret will not be kept, because
    /// the transport, the server or the name of the row was changed.
    NotCarriedOver,
}

/// Formats a model count with grammatically exact singular/plural wording
/// (`"1 model"` vs `"0 models"`, `"2 models"`).
#[must_use]
pub fn format_model_count(count: usize) -> String {
    if count == 1 {
        "1 model".to_owned()
    } else {
        format!("{count} models")
    }
}

/// Computes automatic semantic winner badges (`Fastest TTFT`, `Lowest Cost`, `Highest tok/s`)
/// across all eligible (non-failed, non-cancelled, not ended early) columns of an [`ArenaSession`].
#[must_use]
pub fn compute_arena_badges(session: &ArenaSession) -> Vec<ArenaColumnBadges> {
    let is_eligible = |c: &ArenaColumn| {
        !matches!(
            c.status,
            MessageStatus::Error(_) | MessageStatus::Cancelled | MessageStatus::EndedEarly(_)
        )
    };

    let min_ttft = session
        .columns
        .iter()
        .filter(|c| is_eligible(c))
        .filter_map(|c| c.latency.map(|l| l.ttft_ms))
        .min();
    let min_cost = session
        .columns
        .iter()
        .filter(|c| is_eligible(c))
        .filter_map(|c| c.cost_usd)
        .filter(|c| c.is_finite())
        .min_by(|a, b| a.total_cmp(b));
    let max_tps = session
        .columns
        .iter()
        .filter(|c| is_eligible(c))
        .filter_map(|c| c.latency.and_then(|l| l.measured_tokens_per_sec()))
        .max_by(|a, b| a.total_cmp(b));

    session
        .columns
        .iter()
        .map(|col| {
            if !is_eligible(col) {
                return ArenaColumnBadges::default();
            }
            ArenaColumnBadges {
                fastest_ttft: min_ttft.is_some() && col.latency.map(|l| l.ttft_ms) == min_ttft,
                lowest_cost: min_cost.is_some_and(|m| {
                    col.cost_usd
                        .is_some_and(|c| c.is_finite() && (c - m).abs() < 1e-9)
                }),
                highest_tps: max_tps.is_some_and(|m| {
                    col.latency
                        .and_then(|l| l.measured_tokens_per_sec())
                        .is_some_and(|t| (t - m).abs() < 0.05)
                }),
            }
        })
        .collect()
}

/// Returns `true` when `draft` starts with the `/image` command.
fn is_image_command(draft: &str) -> bool {
    shale_core::parse_slash_invocation(draft).is_some_and(|(command, _)| command == "/image")
}

/// Derives a safe, path-traversal-free export filename from a conversation title.
///
/// Always produces a descriptive slug (never bare `"conversation.md"` / `"conversation.json"`).
#[must_use]
pub fn sanitized_export_filename(title: &str, format: ExportFormat) -> String {
    let ext = match format {
        ExportFormat::Markdown => "md",
        ExportFormat::Json => "json",
        ExportFormat::Html(_) => "html",
    };
    let stem = shale_core::export_filename_stem(title)
        .filter(|stem| stem != "conversation")
        .unwrap_or_else(|| "shale-thread".to_owned());
    format!("{stem}.{ext}")
}

/// Validates a global shortcut accelerator string in the UI before dispatching
/// [`AppCommand::RebindGlobalShortcut`], with the rules the hotkey daemon uses.
/// Returns the canonical form of the shortcut, or the reason to show the user.
pub fn validate_global_shortcut_input(raw: &str) -> Result<String, String> {
    let shortcut = parse_shortcut(raw).map_err(|err| format!("Invalid shortcut: {err}."))?;
    global_shortcut_rules()
        .check(shortcut)
        .map_err(|rejection| format!("{rejection}."))?;
    Ok(shortcut.canonical_string())
}

/// Formats a canonical global shortcut (e.g. `"CmdOrCtrl+Shift+Space"`) for display
/// on the current platform (`"⌘⇧Space"` on macOS, `"Ctrl+Shift+Space"` elsewhere).
#[must_use]
pub fn format_global_shortcut_display(canonical: &str) -> String {
    let canonical = canonical.trim();
    if canonical.is_empty() {
        return GlobalShortcut::default_quick_ask().format_for_platform(Platform::current());
    }
    // An unreadable saved value is shown as it is, so the user can recognize it.
    parse_shortcut(canonical).map_or_else(
        |_| canonical.to_owned(),
        |shortcut| shortcut.format_for_platform(Platform::current()),
    )
}

/// Shortens verbose preset titles into crisp, un-truncated labels for the sticky composer pill.
#[must_use]
pub fn short_preset_label(name: &str) -> String {
    let trimmed = name.trim();
    match trimmed {
        "General Assistant" | "General" => "General".into(),
        "Rust & Systems Engineer" => "Systems".into(),
        "Code Reviewer" => "Reviewer".into(),
        "Technical Writer" => "Writer".into(),
        "Research Analyst" => "Research".into(),
        other if other.chars().count() <= 14 => other.to_owned(),
        other => {
            if let Some(first_word) = other.split_whitespace().next()
                && first_word.chars().count() >= 4
                && first_word.chars().count() <= 14
            {
                first_word.to_owned()
            } else {
                let prefix: String = other.chars().take(12).collect();
                format!("{prefix}…")
            }
        }
    }
}

impl ShaleUiState {
    /// Formats a UTC message timestamp as `HH:MM` for display in message headers.
    ///
    /// Uses [`Self::timestamp_offset`] when explicitly configured; otherwise converts
    /// the stored UTC timestamp into the system's local timezone without mutating it.
    #[must_use]
    pub fn format_message_timestamp(&self, ts: DateTime<Utc>) -> String {
        match self.timestamp_offset {
            Some(offset) => format_message_timestamp_in(ts, &offset),
            None => format_message_timestamp_local(ts),
        }
    }

    /// Formats `now` as the user's calendar day (`YYYY-MM-DD`) for the `{{date}}` built-in.
    ///
    /// Uses the same timezone as [`Self::format_message_timestamp`].
    #[must_use]
    pub fn format_prompt_date(&self, now: DateTime<Utc>) -> String {
        match self.timestamp_offset {
            Some(offset) => now.with_timezone(&offset).date_naive(),
            None => now.with_timezone(&Local).date_naive(),
        }
        .format("%Y-%m-%d")
        .to_string()
    }

    /// Returns whether Enter runs the highlighted picker entry instead of sending `draft`.
    ///
    /// The picker also matches titles, tags and descriptions, so a message such as `/api` can
    /// keep it open without naming a command. Enter runs an entry only when `draft` starts a
    /// command name or the user moved the highlight; otherwise nothing is highlighted. The name
    /// of a server prompt may be typed without its server, if nothing else comes first.
    #[must_use]
    pub fn slash_menu_enter_applies(&self, draft: &str) -> bool {
        let typed = draft.trim_start().to_ascii_lowercase();
        let items = self.filtered_slash_menu_items(draft);
        let starts_prompt_name = |item: &SlashMenuItem| {
            let SlashMenuItem::McpPrompt(prompt) = item else {
                return false;
            };
            let name = prompt.command.split_once(':').map_or("", |(_, name)| name);
            let typed = typed.trim_start_matches('/');
            !typed.is_empty() && name.to_ascii_lowercase().starts_with(typed)
        };
        self.slash_menu_navigated
            || items
                .iter()
                .any(|item| item.name().to_ascii_lowercase().starts_with(&typed))
            || items.first().is_some_and(starts_prompt_name)
    }

    /// Lists everything the Composer `/` menu offers for `draft`.
    ///
    /// The order decides what `Enter` runs, so nothing an MCP server supplies may
    /// come before Shale's own entries:
    /// 1. the built-in action (`/fork`, `/arena`, `/image`, `/system`, `/export`, `/theme`,
    ///    `/clear`) whose name was typed in full,
    /// 2. saved [`PromptTemplate`]s (sorted by fuzzy relevance & `use_count`),
    /// 3. other matching built-in actions,
    /// 4. MCP server prompts, always named `/server:prompt`: first the one whose
    ///    name was typed in full, then the others grouped by server.
    ///
    /// Returns matches only when `draft` starts with `/` and contains no whitespace yet.
    #[must_use]
    pub fn filtered_slash_menu_items(&self, draft: &str) -> Vec<SlashMenuItem> {
        let trimmed = draft.trim_start();
        if !trimmed.starts_with('/') || trimmed.contains(char::is_whitespace) {
            return Vec::new();
        }
        let needle = trimmed.to_ascii_lowercase();
        let rest = needle.trim_start_matches('/');
        let exact_action = BUILTIN_SLASH_ACTIONS.iter().find(|cmd| cmd.name == needle);
        let mut items: Vec<SlashMenuItem> = exact_action
            .into_iter()
            .map(|cmd| SlashMenuItem::Action(*cmd))
            .collect();
        items.extend(
            self.prompt_library
                .search(trimmed)
                .into_iter()
                .map(|m| SlashMenuItem::Prompt(m.template.clone())),
        );
        items.extend(
            BUILTIN_SLASH_ACTIONS
                .iter()
                .filter(|cmd| exact_action.is_none_or(|exact| exact.name != cmd.name))
                .filter(|cmd| {
                    needle == "/"
                        || cmd.name.to_ascii_lowercase().starts_with(&needle)
                        || cmd.description.to_ascii_lowercase().contains(rest)
                })
                .map(|cmd| SlashMenuItem::Action(*cmd)),
        );
        // The catalog lists one server after another, so order gives the groups.
        let prompts = &self.mcp_catalog.prompts;
        let exact_prompt = needle
            .contains(':')
            .then(|| {
                prompts.iter().position(|prompt| {
                    self.mcp_prompt_command(prompt)
                        .eq_ignore_ascii_case(&needle)
                })
            })
            .flatten();
        items.extend(
            exact_prompt
                .into_iter()
                .chain((0..prompts.len()).filter(|idx| Some(*idx) != exact_prompt))
                .filter_map(|idx| {
                    let prompt = &prompts[idx];
                    let command = self.mcp_prompt_command(prompt);
                    let matched = [
                        command.as_str(),
                        prompt.title.as_deref().unwrap_or(""),
                        prompt.description.as_str(),
                    ]
                    .iter()
                    .any(|text| text.to_ascii_lowercase().contains(rest));
                    matched.then(|| {
                        SlashMenuItem::McpPrompt(McpPromptMenuItem {
                            command,
                            server_name: self.mcp_server_name(&prompt.server_id),
                            prompt: prompt.clone(),
                        })
                    })
                })
                .take(MAX_MCP_PROMPT_MENU_ITEMS),
        );
        items
    }

    /// Name under which a server prompt is shown and typed: `/server:prompt`.
    ///
    /// The prefix is always there, so no prompt name can pass for a built-in
    /// command, whatever letters or case it uses. Spaces and invisible characters
    /// become `-`, so a name can neither look blank nor hide a part of itself.
    #[must_use]
    pub fn mcp_prompt_command(&self, prompt: &McpPromptSpec) -> String {
        format!(
            "/{}:{}",
            self.mcp_server_name(&prompt.server_id),
            prompt.name
        )
        .replace(
            |c: char| c.is_whitespace() || c.is_control() || shale_core::is_invisible_char(c),
            "-",
        )
    }

    /// Returns `(scope_chip_label, is_custom_override)` for the active thread's effective system prompt.
    #[must_use]
    pub fn system_prompt_scope_label(&self) -> (String, bool) {
        let active_prompt = self
            .model_params
            .system_prompt
            .as_deref()
            .unwrap_or("")
            .trim();
        if self.next_turn_instructions().source == PromptSource::Folder
            && let Some(preset) = self.active_preset()
        {
            return (format!("{} from the folder", preset.name), false);
        }
        if let Some(preset) = self.nameable_preset() {
            let preset_prompt = preset.system_prompt.trim();
            if active_prompt.is_empty() || active_prompt == preset_prompt {
                return (format!("Inherited from {}", preset.name), false);
            }
            return ("Custom override".to_owned(), true);
        }
        if active_prompt.is_empty() {
            ("Default".to_owned(), false)
        } else {
            ("Custom override".to_owned(), true)
        }
    }
}

/// Summarizes request parameters on one line, listing only the values that are set.
#[must_use]
pub fn describe_model_params(params: &ModelParams) -> String {
    let mut parts = Vec::new();
    if let Some(temperature) = params.temperature {
        parts.push(format!("temp {temperature:.2}"));
    }
    if let Some(top_p) = params.top_p {
        parts.push(format!("top-p {top_p:.2}"));
    }
    if let Some(max_tokens) = params.max_tokens {
        parts.push(format!("max {max_tokens} tok"));
    }
    if let Some(effort) = params.reasoning_effort {
        parts.push(format!("{effort} reasoning"));
    }
    if params
        .system_prompt
        .as_deref()
        .is_none_or(|prompt| prompt.trim().is_empty())
    {
        parts.push("no system prompt".to_owned());
    }
    if parts.is_empty() {
        "provider defaults".to_owned()
    } else {
        parts.join(" · ")
    }
}

/// Filters built-in Composer `/` slash commands for a composer input value.
///
/// Returns matching commands only when `draft` begins with `/` and has no whitespace yet.
#[must_use]
pub fn filtered_slash_commands(draft: &str) -> Vec<&'static SlashCommand> {
    let trimmed = draft.trim_start();
    if !trimmed.starts_with('/') || trimmed.contains(char::is_whitespace) {
        return Vec::new();
    }
    let needle = trimmed.to_lowercase();
    BUILTIN_SLASH_COMMANDS
        .iter()
        .filter(|cmd| {
            needle == "/"
                || cmd.name.to_lowercase().starts_with(&needle)
                || cmd.description.to_lowercase().contains(&needle[1..])
        })
        .collect()
}

/// Least source text that a branch-map preview is made from.
const MIN_PREVIEW_SOURCE_BYTES: usize = 4 * 1024;

/// Formats a single-line plain-text branch-map preview by stripping Markdown syntax
/// (headings, blockquotes, list markers, emphasis, inline code, images, links) and
/// collapsing whitespace, truncated cleanly to `max_chars` characters.
#[must_use]
pub fn format_branch_preview(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    // The start of a long message fills the preview. Parsing all of it would delay a frame.
    let head = raw.floor_char_boundary(max_chars.saturating_mul(16).max(MIN_PREVIEW_SOURCE_BYTES));
    let plain = strip_markdown_plain(raw.get(..head).unwrap_or(raw));
    let unlinked = strip_inline_markdown_links(&plain);
    let cleaned = unlinked.replace("~~", "").replace(['*', '_'], "");

    let mut collapsed = String::with_capacity(cleaned.len().min(max_chars.saturating_mul(2)));
    for word in cleaned.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(word);
    }

    let mut chars = collapsed.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() || head < raw.len() {
        let trimmed = truncated.trim_end();
        format!("{trimmed}…")
    } else {
        truncated
    }
}

/// Replaces inline Markdown links `[label](url)` and images `![alt](url)` with their visible text.
fn strip_inline_markdown_links(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let is_image = bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'[');
        let is_link = bytes[i] == b'[';
        if (is_image || is_link)
            && let Some(start_bracket) = Some(if is_image { i + 1 } else { i })
            && let Some(rel_close) = input.get(start_bracket + 1..).and_then(|s| s.find("]("))
        {
            let label_start = start_bracket + 1;
            let label_end = label_start + rel_close;
            let url_start = label_end + 2;
            if let Some(rel_paren) = input.get(url_start..).and_then(|s| s.find(')')) {
                if let Some(label) = input.get(label_start..label_end) {
                    out.push_str(label);
                }
                i = url_start + rel_paren + 1;
                continue;
            }
        }
        if let Some(ch) = input.get(i..).and_then(|s| s.chars().next()) {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Counts words in a message body.
///
/// Words are whitespace-delimited, except that each Han, Kana, Bopomofo, Hangul, and Thai
/// character counts as one word, because most of those scripts put no spaces between words.
#[must_use]
pub fn word_count(text: &str) -> usize {
    text.split_whitespace().map(words_in_token).sum()
}

/// Counts the words in one whitespace-delimited `token`.
///
/// A token without per-character scripts is one word, whatever its punctuation. In a mixed
/// token such as `"Rust（语言）"`, each run of other letters or digits is one more word and
/// punctuation only separates.
fn words_in_token(token: &str) -> usize {
    if token.is_ascii() {
        return 1;
    }
    let mut per_character_words = 0usize;
    let mut other_runs = 0usize;
    let mut in_other_run = false;
    for ch in token.chars() {
        if extends_previous_character(ch) {
            continue;
        }
        if counts_as_own_word(ch) {
            per_character_words += 1;
            in_other_run = false;
        } else if ch.is_alphanumeric() {
            if !in_other_run {
                other_runs += 1;
            }
            in_other_run = true;
        } else {
            in_other_run = false;
        }
    }
    if per_character_words == 0 {
        1
    } else {
        per_character_words + other_runs
    }
}

/// Whether [`word_count`] counts `ch` as a word by itself.
const fn counts_as_own_word(ch: char) -> bool {
    matches!(
        ch,
        // Thai consonants, vowels written on the line, and repetition signs.
        '\u{0E01}'..='\u{0E30}' | '\u{0E32}' | '\u{0E40}'..='\u{0E46}'
        // Hangul: leading Jamo (one per decomposed syllable), compatibility Jamo, syllables.
        | '\u{1100}'..='\u{115F}' | '\u{3131}'..='\u{318E}' | '\u{A960}'..='\u{A97C}'
        | '\u{AC00}'..='\u{D7A3}'
        // Hiragana and Katakana, including the prolonged sound mark and halfwidth forms.
        | '\u{3041}'..='\u{3096}' | '\u{309D}'..='\u{309F}' | '\u{30A1}'..='\u{30FA}'
        | '\u{30FC}'..='\u{30FF}' | '\u{31F0}'..='\u{31FF}' | '\u{FF66}'..='\u{FF9D}'
        // Bopomofo.
        | '\u{3105}'..='\u{312F}' | '\u{31A0}'..='\u{31BF}'
        // Han ideographs, their iteration and numeral signs, and the supplementary planes.
        | '\u{3005}'..='\u{3007}' | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}'
        | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{3FFFD}'
    )
}

/// Whether `ch` is a mark that [`word_count`] treats as part of the character before it, so
/// that composed and decomposed forms of the same text have the same count.
const fn extends_previous_character(ch: char) -> bool {
    matches!(
        ch,
        // Thai vowel signs and tone marks.
        '\u{0E31}' | '\u{0E33}'..='\u{0E3A}' | '\u{0E47}'..='\u{0E4E}'
        // Vowel and trailing Jamo of a decomposed Hangul syllable.
        | '\u{1160}'..='\u{11FF}' | '\u{D7B0}'..='\u{D7FB}'
        // Combining and halfwidth Kana voicing marks.
        | '\u{3099}' | '\u{309A}' | '\u{FF9E}' | '\u{FF9F}'
    )
}

/// Lowercases a trimmed search query consistently per character (matching the haystack
/// lowercasing path) with Greek final-sigma normalization (`ς` → `σ`).
fn lowercase_find_needle(trimmed_query: &str) -> String {
    if trimmed_query.is_ascii() {
        return trimmed_query.to_ascii_lowercase();
    }
    trimmed_query
        .chars()
        .flat_map(char::to_lowercase)
        .map(normalize_lowercase_char)
        .collect()
}

/// Internal streaming matcher shared by [`find_case_insensitive_ranges`] and
/// [`ShaleUiState::recompute_in_chat_find_matches`]. Reuses `lower_buf` across calls
/// and avoids allocating a byte-offset map whenever every character in `haystack`
/// preserves its UTF-8 byte length upon lowercasing (the overwhelmingly common case
/// even for non-ASCII LLM output containing em-dashes, smart quotes, or emoji).
fn find_case_insensitive_ranges_with_needle(
    haystack: &str,
    trimmed_query: &str,
    lower_needle: &str,
    lower_buf: &mut String,
    mut on_match: impl FnMut(Range<usize>),
) {
    if trimmed_query.is_empty() || lower_needle.is_empty() || haystack.is_empty() {
        return;
    }

    if haystack.is_ascii() && trimmed_query.is_ascii() {
        lower_buf.clear();
        lower_buf.reserve(haystack.len().saturating_sub(lower_buf.capacity()));
        lower_buf.push_str(haystack);
        lower_buf.make_ascii_lowercase();
        for (start, matched) in lower_buf.match_indices(lower_needle) {
            on_match(start..(start + matched.len()));
        }
        return;
    }

    lower_buf.clear();
    lower_buf.reserve(haystack.len().saturating_sub(lower_buf.capacity()));

    // Lazily allocated only if a character's lowercased form changes UTF-8 byte length
    // or expands into multiple characters (e.g. `'İ'` -> `"i\u{307}"`).
    // Stores `(orig_start, orig_end)` as `u32` pairs (half the size of `(usize, usize)`).
    let mut byte_map: Option<Vec<(u32, u32)>> = None;

    for (orig_start, ch) in haystack.char_indices() {
        let orig_len = ch.len_utf8();
        let orig_end = orig_start + orig_len;
        let before = lower_buf.len();
        let mut lower_count = 0usize;
        for lc in ch.to_lowercase() {
            lower_buf.push(normalize_lowercase_char(lc));
            lower_count += 1;
        }
        let added = lower_buf.len() - before;

        if byte_map.is_none() && (lower_count != 1 || added != orig_len) {
            // Backfill 1:1 char spans for the prefix `[0..orig_start]` where every
            // prior char mapped 1:1 with identical UTF-8 byte length.
            let mut map = Vec::with_capacity(haystack.len().max(lower_buf.len()));
            for (prev_start, prev_ch) in haystack[..orig_start].char_indices() {
                let prev_len = prev_ch.len_utf8();
                let (Ok(ps), Ok(pe)) = (
                    u32::try_from(prev_start),
                    u32::try_from(prev_start + prev_len),
                ) else {
                    return;
                };
                for _ in 0..prev_len {
                    map.push((ps, pe));
                }
            }
            byte_map = Some(map);
        }

        if let Some(map) = byte_map.as_mut() {
            let (Ok(os), Ok(oe)) = (u32::try_from(orig_start), u32::try_from(orig_end)) else {
                return;
            };
            for _ in 0..added {
                map.push((os, oe));
            }
        }
    }

    let Some(byte_map) = byte_map else {
        // Every character mapped 1:1 with identical UTF-8 byte length, so byte offsets
        // and char boundaries in `lower_buf` match `haystack` identically.
        for (start, matched) in lower_buf.match_indices(lower_needle) {
            let end = start + matched.len();
            if start < end && haystack.is_char_boundary(start) && haystack.is_char_boundary(end) {
                on_match(start..end);
            }
        }
        return;
    };

    let mut last_end = 0usize;
    for (lo_start, matched) in lower_buf.match_indices(lower_needle) {
        let lo_end = lo_start + matched.len();
        let Some(&(orig_start, _)) = byte_map.get(lo_start) else {
            continue;
        };
        let Some(&(_, orig_end)) = lo_end.checked_sub(1).and_then(|idx| byte_map.get(idx)) else {
            continue;
        };
        let orig_start = orig_start as usize;
        let orig_end = orig_end as usize;
        if orig_start >= orig_end
            || orig_start < last_end
            || !haystack.is_char_boundary(orig_start)
            || !haystack.is_char_boundary(orig_end)
        {
            continue;
        }
        last_end = orig_end;
        on_match(orig_start..orig_end);
    }
}

/// Finds all non-overlapping, case-insensitive occurrences of `query` in `haystack`,
/// returning valid UTF-8 byte ranges in the original `haystack` string.
///
/// Performs per-character lowercase matching with Greek final-sigma normalization (`ς` → `σ`),
/// not full Unicode case folding (e.g., `ß` vs `SS`). Handles Unicode lowercase mappings that
/// change UTF-8 byte length (e.g., `'İ'` → `"i\u{307}"`) by lazily tracking each lowercased
/// byte back to its originating character span in `haystack`.
#[must_use]
pub fn find_case_insensitive_ranges(haystack: &str, query: &str) -> Vec<Range<usize>> {
    let trimmed = query.trim();
    if trimmed.is_empty() || haystack.is_empty() {
        return Vec::new();
    }
    let lower_needle = lowercase_find_needle(trimmed);
    let mut lower_buf = String::new();
    let mut ranges = Vec::new();
    find_case_insensitive_ranges_with_needle(
        haystack,
        trimmed,
        &lower_needle,
        &mut lower_buf,
        |range| ranges.push(range),
    );
    ranges
}

/// Returns `true` if a [`SearchHit`] contains code markers in its snippet or backing message.
#[must_use]
pub fn search_hit_has_code(hit: &SearchHit, active_tree: Option<&ConversationTree>) -> bool {
    if hit.snippet.contains("```") || hit.snippet.contains('`') {
        return true;
    }
    if let Some(tree) = active_tree
        && let Some(msg) = tree.get(hit.message_id)
    {
        return msg.content.contains("```") || msg.content.contains('`');
    }
    false
}

fn upsert_tool_call(list: &mut Vec<ToolCallRecord>, updated: ToolCallRecord) {
    if let Some(existing) = list.iter_mut().find(|tc| tc.id == updated.id) {
        *existing = updated;
    } else {
        list.push(updated);
    }
}

/// Shortens long model identifiers into compact pill labels.
#[must_use]
pub fn short_model_label(model_id: &str) -> String {
    let stripped = model_id
        .strip_prefix("anthropic/")
        .or_else(|| model_id.strip_prefix("openai/"))
        .or_else(|| model_id.strip_prefix("google/"))
        .unwrap_or(model_id);
    if stripped.chars().count() > 26 {
        let prefix: String = stripped.chars().take(23).collect();
        format!("{prefix}...")
    } else {
        stripped.to_owned()
    }
}

/// Formats relative elapsed time concisely against an explicit `now` timestamp (`2m`, `2h`, `3d`).
#[must_use]
pub fn relative_time_short_at(ts: chrono::DateTime<Utc>, now: chrono::DateTime<Utc>) -> String {
    let secs = (now - ts).num_seconds().max(0);
    if secs < 60 {
        "now".into()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// Formats relative elapsed time concisely for sidebar thread rows (`2m`, `2h`, `3d`).
#[must_use]
pub fn relative_time_short(ts: chrono::DateTime<Utc>) -> String {
    relative_time_short_at(ts, Utc::now())
}

/// Formats a UTC message timestamp as `HH:MM` in an explicit timezone.
///
/// Accepting an explicit [`chrono::TimeZone`] (such as [`chrono::FixedOffset`])
/// keeps timestamp conversion tests deterministic regardless of the host timezone.
#[must_use]
pub fn format_message_timestamp_in<Tz: TimeZone>(ts: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    ts.with_timezone(tz).format("%H:%M").to_string()
}

/// Formats a UTC message timestamp as `HH:MM` in the user's local timezone.
#[must_use]
pub fn format_message_timestamp_local(ts: DateTime<Utc>) -> String {
    format_message_timestamp_in(ts, &Local)
}

/// Spreads the demo spend over the last 30 days, so the chart adds up to the demo total.
fn demo_usage_by_day(summary: &CostSummary) -> UsageByDay {
    const DAYS: u64 = 30;
    let today = Utc::now().date_naive();
    let mut by_day = UsageByDay::from_rows(&[], Some(today - Duration::days(29)), today);
    for model in &summary.by_model {
        let count = model.request_count;
        let usage = TokenUsage {
            input_tokens: model.usage.input_tokens / count,
            output_tokens: model.usage.output_tokens / count,
            ..TokenUsage::default()
        };
        for request in 0..count {
            // Squares spread unevenly over the days, as real usage does.
            let days_ago = (request * request + count) % DAYS;
            by_day.add(
                today - Duration::days(days_ago as i64),
                model.provider_kind,
                &UsageTotals::of_requests(1, usage, Some(model.cost_usd / count as f64)),
            );
        }
    }
    by_day
}

/// Builds a rich, realistic showcase state for demo previews and offscreen visual tests.
///
/// Includes 12 threads (2 pinned, `"Shale / Rust"` folder), an active branched thread
/// (`< 2/3 >`) with Rust syntax-highlighted code, a 4-column Markdown table, an inline
/// pending MCP `filesystem/read_file` approval card, a streaming reply with live tok/s
/// sparkline, a 4-column Arena session comparing Claude/GPT/Gemini/Llama with a starred
/// winner, populated Usage & Cost analytics, and configured Providers & MCP servers.
#[must_use]
pub fn demo_showcase_state() -> ShaleUiState {
    let now = Utc::now();
    let rust_folder = Folder::new("Shale / Rust", 0);
    let rust_folder_id = rust_folder.id;

    let presets = builtin_presets();
    let rust_preset_id = presets
        .iter()
        .find(|p| p.name.contains("Rust"))
        .map(|p| p.id);

    // Active conversation with 3 sibling branches so `< 2/3 >` and Inspector Branch Map light up.
    let mut active_conv = Conversation::new("GPUI Virtualized Scroll & MCP Tools");
    active_conv.pinned = true;
    active_conv.folder_id = Some(rust_folder_id);
    active_conv.preset_id = rust_preset_id;
    active_conv.created_at = now - Duration::minutes(42);
    active_conv.updated_at = now - Duration::seconds(18);
    let active_conv_id = active_conv.id;

    let mut tree = ConversationTree::new(active_conv);

    let mut u1 = Message::user(
        active_conv_id,
        None,
        "How should we structure variable-height message virtualization in GPUI so a 10,000-message transcript scrolls at 120 FPS without layout jitter during streaming?",
    );
    u1.created_at = now - Duration::minutes(41);
    let u1_id = tree.insert_message(u1).unwrap_or_else(|_| MessageId::new());

    // Branch 1 of 3 (earlier alternative answer)
    let mut a1_alt1 = Message::assistant(
        active_conv_id,
        Some(u1_id),
        ProviderKind::OpenAi,
        "gpt-6.2-sol",
        "You can render rows with `uniform_list`, but variable-height Markdown blocks will clip unless heights are precomputed.",
        MessageStatus::Complete,
    );
    a1_alt1.created_at = now - Duration::minutes(40);
    a1_alt1.usage = Some(TokenUsage {
        input_tokens: 410,
        output_tokens: 185,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    a1_alt1.latency = Some(ResponseLatency::from_metrics(290, 2100, 88));
    let _ = tree.insert_message(a1_alt1);

    // Branch 2 of 3 (active main branch with table + syntax-highlighted Rust code block)
    let rich_markdown = r#"### Variable-Height Virtualization on GPUI `SumTree`

> Keep row measurement lazy inside `ListState` and coalesce streaming deltas on an `8 ms` tick so 10,000-message threads stay locked at 120 FPS.

| Primitive | Layout Cost | Variable Height | Tail Follow |
| --- | --- | --- | --- |
| `MessageScroller` | O(log N) SumTree | Native | Built-in |
| `v_virtual_list` | O(log N) prefix | Pre-measured | Manual |

```rust
pub fn apply_stream_chunk(scroller: &Entity<MessageScrollerState>, ix: usize, cx: &mut App) {
    scroller.update(cx, |s, cx| s.remeasure_items(ix..ix + 1, cx));
}
```"#;

    let mut a1_main = Message::assistant(
        active_conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        rich_markdown,
        MessageStatus::Complete,
    );
    a1_main.created_at = now - Duration::minutes(38);
    a1_main.reasoning = Some(
        "Comparing GPUI ListState SumTree measurement against VirtualListScrollHandle prefix sums. ListState handles dynamic Markdown reflow and FollowMode::Tail natively without pre-computing every off-screen block height.".into(),
    );
    a1_main.usage = Some(TokenUsage {
        input_tokens: 1_840,
        output_tokens: 612,
        reasoning_tokens: 190,
        cached_tokens: 1_200,
        cache_creation_tokens: 0,
    });
    a1_main.latency = Some(ResponseLatency::from_metrics(142, 7_280, 612));
    let a1_main_id = tree
        .insert_message(a1_main)
        .unwrap_or_else(|_| MessageId::new());

    // Branch 3 of 3 (third sibling so `< 2/3 >` shows 3 siblings with branch 2 active)
    let mut a1_alt3 = Message::assistant(
        active_conv_id,
        Some(u1_id),
        ProviderKind::Google,
        "gemini-4-hydrogen",
        "Another option is pre-rendering Markdown paragraphs into cached text runs on a background worker and indexing block heights in a B-tree.",
        MessageStatus::Complete,
    );
    a1_alt3.created_at = now - Duration::minutes(36);
    a1_alt3.usage = Some(TokenUsage {
        input_tokens: 420,
        output_tokens: 210,
        reasoning_tokens: 95,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    let _ = tree.insert_message(a1_alt3);

    // Follow-up user turn under branch 2 (`a1_main_id`)
    let mut u2 = Message::user(
        active_conv_id,
        Some(a1_main_id),
        "Check `crates/shale-core/Cargo.toml` via MCP so we can verify zero network or disk dependencies leaked into the core crate.",
    );
    u2.created_at = now - Duration::minutes(4);
    let u2_id = tree.insert_message(u2).unwrap_or_else(|_| MessageId::new());

    // Assistant turn with a Pending MCP tool approval card + streaming text
    let mut pending_call = ToolCallRecord::pending(
        "filesystem",
        "read_file",
        json!({
            "path": "crates/shale-core/Cargo.toml",
            "max_lines": 120
        }),
    );
    pending_call.provider_call_id = Some("toolu_01ShaleReadCargo".into());
    pending_call.started_at = now - Duration::seconds(14);

    let mut a2 = Message::assistant(
        active_conv_id,
        Some(u2_id),
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        "Waiting for approval on `filesystem/read_file` to inspect `crates/shale-core/Cargo.toml` and verify zero network or disk I/O.",
        MessageStatus::Streaming,
    );
    a2.created_at = now - Duration::seconds(18);
    a2.reasoning = Some(
        "The user wants to audit `shale-core` dependencies. Requesting explicit read approval on `crates/shale-core/Cargo.toml` before summarizing.".into(),
    );
    a2.tool_calls = vec![pending_call];
    a2.usage = Some(TokenUsage {
        input_tokens: 2_640,
        output_tokens: 348,
        reasoning_tokens: 112,
        cached_tokens: 1_840,
        cache_creation_tokens: 0,
    });
    a2.latency = Some(ResponseLatency::from_metrics(138, 4_120, 348));
    let _ = tree.insert_message(a2);

    // Sidebar conversations (12 realistic threads: 2 pinned, folder items, and dated threads)
    let make_summary = |id: ConversationId,
                        title: &str,
                        folder_id: Option<FolderId>,
                        pinned: bool,
                        ago: Duration,
                        count: usize,
                        preview: &str| ConversationSummary {
        id,
        title: title.into(),
        folder_id,
        pinned,
        preset_id: rust_preset_id,
        created_at: now - ago - Duration::minutes(10),
        updated_at: now - ago,
        message_count: count,
        preview: Some(preview.into()),
    };

    let conversations = vec![
        make_summary(
            active_conv_id,
            "GPUI Virtualized Scroll & MCP Tools",
            Some(rust_folder_id),
            true,
            Duration::seconds(18),
            6,
            "Variable-height virtualization on GPUI SumTree...",
        ),
        make_summary(
            ConversationId::new(),
            "SQLite FTS5 BM25 Ranking & Snippets",
            Some(rust_folder_id),
            true,
            Duration::minutes(35),
            14,
            "Using porter unicode61 tokenizer with safe quoting...",
        ),
        make_summary(
            ConversationId::new(),
            "SSE Parser Split UTF-8 Chunk Edge Cases",
            Some(rust_folder_id),
            false,
            Duration::hours(2),
            8,
            "Buffer incomplete multi-byte sequences across frames...",
        ),
        make_summary(
            ConversationId::new(),
            "Anthropic Prompt Caching Cost Audit",
            None,
            false,
            Duration::hours(3),
            10,
            "Cache read tokens billed at 10% of base input rate...",
        ),
        make_summary(
            ConversationId::new(),
            "Zero-Allocation Branch Tree Traversal",
            Some(rust_folder_id),
            false,
            Duration::hours(5),
            6,
            "3-state DFS detects cycles in O(N) time...",
        ),
        make_summary(
            ConversationId::new(),
            "macOS Keychain & SecretKey Zeroize",
            None,
            false,
            Duration::hours(7),
            9,
            "Volatile write across buffer capacity on Drop...",
        ),
        make_summary(
            ConversationId::new(),
            "Ollama Qwen 4 Quantization Bench",
            None,
            false,
            Duration::hours(26),
            12,
            "Q4_K_M sustains 54 tok/s on M3 Max...",
        ),
        make_summary(
            ConversationId::new(),
            "Zed Theme JSON Palette Importer",
            None,
            false,
            Duration::hours(30),
            5,
            "Mapping Zed style tokens to GPUI ThemeColor...",
        ),
        make_summary(
            ConversationId::new(),
            "MCP Stdio Transport Environment Sandbox",
            None,
            false,
            Duration::days(3),
            11,
            "Clear inherited API keys before spawning child...",
        ),
        make_summary(
            ConversationId::new(),
            "ChatGPT conversations.json Tree Import",
            None,
            false,
            Duration::days(4),
            7,
            "Re-parent children through dropped tool nodes...",
        ),
        make_summary(
            ConversationId::new(),
            "WGPU Offscreen Screenshot Harness",
            None,
            false,
            Duration::days(6),
            4,
            "HeadlessAppContext renders deterministic 1440x900 PNGs...",
        ),
        make_summary(
            ConversationId::new(),
            "Keyboard-First Command Palette Spec",
            None,
            false,
            Duration::days(9),
            8,
            "Grouped actions, fuzzy matching, and live theme preview...",
        ),
    ];

    // 4-Column Arena Session comparing Claude, GPT, Gemini, and local Llama
    let mut arena_cols = vec![
        ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-5-5",
            ModelParams::default(),
        ),
        ArenaColumn::new(ProviderKind::OpenAi, "gpt-6.2-sol", ModelParams::default()),
        ArenaColumn::new(
            ProviderKind::Google,
            "gemini-4-hydrogen",
            ModelParams::default(),
        ),
        ArenaColumn::new(
            ProviderKind::Ollama,
            "qwen4:35b-a3b",
            ModelParams::default(),
        ),
    ];

    arena_cols[0].content = "Use a single `mpsc` channel from GPUI to Tokio, coalescing SSE deltas on an **8 ms** tick:\n\n```rust\nwhile let Some(c) = rx.next() {\n    buf.push_str(&c);\n    if elapsed >= frame_8ms {\n        emit(take(&mut buf));\n    }\n}\n```\n\nThis bounds UI redraws to 120 Hz and avoids per-token layout thrash.".into();
    arena_cols[0].status = MessageStatus::Complete;
    arena_cols[0].usage = Some(TokenUsage {
        input_tokens: 420,
        output_tokens: 312,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    arena_cols[0].latency = Some(ResponseLatency::from_metrics(184, 3_620, 312));
    arena_cols[0].cost_usd = estimate_cost_for_model(
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        &arena_cols[0].usage.unwrap_or_default(),
    );

    arena_cols[1].content = "Keep the GPUI main thread completely non-blocking by batching stream chunks inside a ring buffer:\n\n```rust\npub struct StreamBatcher {\n    pending: String,\n    interval: Duration,\n}\n```\n\nFlush once per animation frame (`~8.3 ms`) and update only the active `TextViewState` via `push_str`.".into();
    arena_cols[1].status = MessageStatus::Complete;
    arena_cols[1].usage = Some(TokenUsage {
        input_tokens: 420,
        output_tokens: 288,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    arena_cols[1].latency = Some(ResponseLatency::from_metrics(246, 3_110, 288));
    arena_cols[1].cost_usd = estimate_cost_for_model(
        ProviderKind::OpenAi,
        "gpt-6.2-sol",
        &arena_cols[1].usage.unwrap_or_default(),
    );

    arena_cols[2].content = "Separate transport parsing from frame scheduling:\n\n1. Parse SSE lines incrementally on a Tokio task.\n2. Accumulate UTF-8 deltas into a reusable `String`.\n3. Notify GPUI on an `8 ms` cadence so 4 parallel Arena columns never exceed `2 ms` of UI CPU work per frame.".into();
    arena_cols[2].status = MessageStatus::Complete;
    arena_cols[2].usage = Some(TokenUsage {
        input_tokens: 420,
        output_tokens: 355,
        reasoning_tokens: 140,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    arena_cols[2].latency = Some(ResponseLatency::from_metrics(312, 4_290, 355));
    arena_cols[2].cost_usd = estimate_cost_for_model(
        ProviderKind::Google,
        "gemini-4-hydrogen",
        &arena_cols[2].usage.unwrap_or_default(),
    );

    arena_cols[3].content = "Running locally via Ollama eliminates network RTT:\n\n- Spawn one stream task per column.\n- Coalesce tokens every `8 ms`.\n- Zero API cost and full offline privacy while sustaining smooth 120 FPS scrolling.".into();
    arena_cols[3].status = MessageStatus::Streaming;
    arena_cols[3].usage = Some(TokenUsage {
        input_tokens: 420,
        output_tokens: 194,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    });
    arena_cols[3].latency = Some(ResponseLatency::from_metrics(118, 2_890, 194));
    arena_cols[3].cost_usd = Some(0.0);

    let mut arena_session = ArenaSession::new(
        "Design an 8ms frame-coalesced token streaming pipeline in Rust + GPUI for 4 parallel LLM streams",
        arena_cols,
    )
    .ok();
    if let Some(session) = &mut arena_session {
        let _ = session.pick_winner(0);
    }

    // Populated Usage & Cost Summary
    let cost_summary = CostSummary::from_breakdowns(vec![
        ModelCostBreakdown {
            provider_kind: ProviderKind::Anthropic,
            model_id: "claude-sonnet-5-5".into(),
            request_count: 68,
            unpriced_requests: 0,
            usage: TokenUsage {
                input_tokens: 412_000,
                output_tokens: 108_400,
                reasoning_tokens: 24_000,
                cached_tokens: 196_000,
                cache_creation_tokens: 0,
            },
            cost_usd: 2.41,
        },
        ModelCostBreakdown {
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-6.2-sol".into(),
            request_count: 52,
            unpriced_requests: 0,
            usage: TokenUsage {
                input_tokens: 328_000,
                output_tokens: 89_200,
                reasoning_tokens: 0,
                cached_tokens: 84_000,
                cache_creation_tokens: 0,
            },
            cost_usd: 1.37,
        },
        ModelCostBreakdown {
            provider_kind: ProviderKind::Google,
            model_id: "gemini-4-hydrogen".into(),
            request_count: 29,
            unpriced_requests: 0,
            usage: TokenUsage {
                input_tokens: 264_000,
                output_tokens: 58_600,
                reasoning_tokens: 19_200,
                cached_tokens: 60_000,
                cache_creation_tokens: 0,
            },
            cost_usd: 0.78,
        },
        ModelCostBreakdown {
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-6-luna".into(),
            request_count: 19,
            unpriced_requests: 0,
            usage: TokenUsage {
                input_tokens: 112_000,
                output_tokens: 31_500,
                reasoning_tokens: 14_800,
                cached_tokens: 18_000,
                cache_creation_tokens: 0,
            },
            cost_usd: 0.26,
        },
        ModelCostBreakdown {
            provider_kind: ProviderKind::Ollama,
            model_id: "qwen4:35b-a3b".into(),
            request_count: 41,
            unpriced_requests: 0,
            usage: TokenUsage {
                input_tokens: 294_000,
                output_tokens: 96_000,
                reasoning_tokens: 0,
                cached_tokens: 0,
                cache_creation_tokens: 0,
            },
            cost_usd: 0.0,
        },
    ]);
    let usage_chart = demo_usage_by_day(&cost_summary).chart();

    // MCP Servers & Tools
    let mcp_servers = vec![
        (
            McpServerConfig {
                id: "filesystem".into(),
                name: "filesystem".into(),
                transport: McpTransport::Stdio {
                    command: "npx".into(),
                    args: vec![
                        "-y".into(),
                        "@modelcontextprotocol/server-filesystem".into(),
                        "./workspace".into(),
                    ],
                    env: BTreeMap::new(),
                },
                enabled: true,
                tool_timeout_secs: None,
            },
            McpServerStatus::Connected { tool_count: 7 },
        ),
        (
            McpServerConfig {
                id: "github".into(),
                name: "github".into(),
                transport: McpTransport::Http {
                    url: "https://api.githubcopilot.com/mcp".into(),
                    headers: BTreeMap::new(),
                },
                enabled: true,
                tool_timeout_secs: None,
            },
            McpServerStatus::Connected { tool_count: 12 },
        ),
        (
            McpServerConfig {
                id: "postgres".into(),
                name: "postgres-readonly".into(),
                transport: McpTransport::Stdio {
                    command: "uvx".into(),
                    args: vec!["mcp-server-postgres".into()],
                    env: BTreeMap::new(),
                },
                enabled: false,
                tool_timeout_secs: None,
            },
            McpServerStatus::Disconnected,
        ),
    ];

    let mcp_tools = vec![
        McpToolSpec {
            server_id: "filesystem".into(),
            name: "read_file".into(),
            description: "Read UTF-8 contents of a file inside the allowed workspace.".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            ..McpToolSpec::default()
        },
        McpToolSpec {
            server_id: "filesystem".into(),
            name: "list_directory".into(),
            description: "List entries in a directory.".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            ..McpToolSpec::default()
        },
        McpToolSpec {
            server_id: "github".into(),
            name: "get_pull_request".into(),
            description: "Fetch metadata and diff summary for a GitHub PR.".into(),
            input_schema: json!({"type": "object", "properties": {"number": {"type": "integer"}}}),
            ..McpToolSpec::default()
        },
    ];

    let mut context_gauge = ContextGauge::default();
    context_gauge.apply(TokenMeasurement::ToolSchemas {
        tokens: estimate_tool_schema_tokens(&mcp_tools),
    });

    let composer_attachments = vec![Attachment {
        id: shale_core::AttachmentId::new(),
        name: "shale_architecture.md".into(),
        mime_type: "text/markdown".into(),
        kind: AttachmentKind::File,
        size_bytes: 14_540,
        path: Some("docs/shale_architecture.md".into()),
        data_base64: None,
    }];

    let quick_ask = QuickAskState {
        prompt: "Fastest Rust link and release size flags on Linux?".into(),
        answered_prompt: Some("Fastest Rust link and release size flags on Linux?".into()),
        answered_by: None,
        response: "Use `mold` with `clang` in `.cargo/config.toml` for sub-second incremental dev links, and combine `lto = \"thin\"`, `strip = true`, `codegen-units = 1`, and `opt-level = \"z\"` in `[profile.release]` to keep a full GPUI desktop binary well under **30 MB**.\n\n```toml\n[profile.release]\nlto = \"thin\"\nstrip = true\ncodegen-units = 1\nopt-level = \"z\"\n```".into(),
        provider_id: None,
        provider: ProviderKind::OpenAi,
        model_id: "gpt-6-luna".into(),
        model_picker_open: false,
        custom_model_selected: false,
        is_streaming: false,
        latency: Some(ResponseLatency::from_metrics(114, 1_420, 126)),
        usage: None,
        pricing: None,
        response_status: Some(MessageStatus::Complete),
        active_request_id: None,
        stopped_request_id: None,
        next_request_id: 1,
        error: None,
        pending_over_budget_confirm: None,
    };

    let demo_citations = vec![
        KnowledgeCitation {
            index: 1,
            folder_name: "shale".into(),
            path: "crates/shale-ui/src/views/thread.rs".into(),
            start_line: 44,
            end_line: 78,
            excerpt: "MessageScroller::new(\"shale-message-scroller\", self.scroller.clone(), ...) with native SumTree variable-height measurement.".into(),
            url: None,
            file_status: KnowledgeFileStatus::Unknown,
        },
        KnowledgeCitation {
            index: 2,
            folder_name: "docs".into(),
            path: "architecture.md".into(),
            start_line: 112,
            end_line: 126,
            excerpt: "Coalesce streaming deltas every 8 ms and call remeasure_items(ix..ix+1) so 10,000-message threads hold 120 FPS.".into(),
            url: None,
            file_status: KnowledgeFileStatus::Unknown,
        },
    ];

    let knowledge_folders = vec![KnowledgeFolder {
        id: "demo-docs".into(),
        name: "docs".into(),
        path: "./docs".into(),
        indexed_files: 24,
        chunk_count: 148,
        semantic_chunk_count: None,
        enabled: true,
        index_report: None,
        index_state: KnowledgeIndexState::Ready,
        last_indexed_at: None,
        storage_bytes: None,
    }];

    let search_hits = vec![
        SearchHit {
            conversation_id: active_conv_id,
            conversation_title: "GPUI Virtualized Scroll & MCP Tools".into(),
            message_id: a1_main_id,
            snippet: "Use `MessageScroller` backed by GPUI's `ListState` (`FollowMode::Tail`) for 10,000-message \u{E000}virtualized\u{E001} scrolling at 120 FPS...".into(),
            role: Role::Assistant,
            created_at: now - Duration::minutes(38),
        },
        SearchHit {
            conversation_id: active_conv_id,
            conversation_title: "GPUI Virtualized Scroll & MCP Tools".into(),
            message_id: u1_id,
            snippet: "How should we structure variable-height \u{E000}virtualized\u{E001} message rendering in GPUI without layout jitter during streaming?".into(),
            role: Role::User,
            created_at: now - Duration::minutes(41),
        },
        SearchHit {
            conversation_id: conversations[1].id,
            conversation_title: "Full-Text Ranking & Snippets".into(),
            message_id: MessageId::new(),
            snippet: "```sql\nSELECT message_id, bm25(messages_fts) FROM messages_fts WHERE messages_fts MATCH '\u{E000}virtualized\u{E001}' LIMIT 50;\n```".into(),
            role: Role::Assistant,
            created_at: now - Duration::minutes(35),
        },
        SearchHit {
            conversation_id: conversations[2].id,
            conversation_title: "Arena 4-Column Synced Scroll".into(),
            message_id: MessageId::new(),
            snippet: "Can we proportionally sync scroll offsets across all four \u{E000}virtualized\u{E001} Arena columns without feedback loops?".into(),
            role: Role::User,
            created_at: now - Duration::hours(2),
        },
    ];

    let mut state = ShaleUiState {
        mode: AppMode::Chat,
        settings_tab: SettingsTab::UsageCost,
        sidebar_collapsed: false,
        inspector_collapsed: true,
        show_perf_chip: false,
        conversations,
        folders: vec![rust_folder],
        active_tree: Some(tree),
        active_provider: ProviderKind::Anthropic,
        active_model_id: DEFAULT_MODEL_ID.into(),
        model_params: ModelParams {
            temperature: Some(0.4),
            top_p: Some(0.95),
            max_tokens: Some(8192),
            reasoning_effort: Some(ReasoningEffort::Medium),
            system_prompt: Some(
                "You are a senior Rust and systems engineer. Prefer zero-copy, idiomatic, benchmark-backed answers."
                    .into(),
            ),
            tools_enabled: true,
            local_only: false,
        },
        configured_keys: vec![
            ProviderKind::Anthropic,
            ProviderKind::OpenAi,
            ProviderKind::Google,
        ],
        providers_loaded: true,
        presets_loaded: true,
        preferences_hydrated: true,
        presets,
        active_preset_id: rust_preset_id,
        mcp_servers,
        elicitations: Vec::new(),
        mcp_tools,
        context_gauge,
        mcp_paused_servers: Vec::new(),
        knowledge_folders,
        composer_attachments,
        arena_session,
        quick_ask,
        monthly_cost_summary: cost_summary.clone(),
        usage_charts: HashMap::from([(CostPeriod::Last30Days, Arc::new(usage_chart))]),
        cost_summaries: HashMap::from([(CostPeriod::Last30Days, cost_summary.clone())]),
        cost_summary,
        search_query: "virtualized".into(),
        search_hits,
        search_elapsed_ms: 4,
        local_ollama_detected: true,
        perf: PerfMetrics {
            rss_mb: 38.4,
            ..PerfMetrics::default()
        },
        token_rate_samples: vec![
            42., 48., 56., 61., 68., 72., 70., 76., 79., 82., 85., 81., 84., 88., 86., 83., 87.,
            90., 85., 84., 86., 89., 87., 84.,
        ],
        ..Default::default()
    };
    state.insert_message_citations(active_conv_id, a1_main_id, demo_citations);
    state.models = builtin_model_catalog();
    let arena_params = state.inherited_arena_params();
    if let Some(session) = &mut state.arena_session {
        for col in &mut session.columns {
            col.params = arena_params.clone();
        }
    }
    state.arena_slots = state.resolved_arena_targets();
    state
}

/// Builds a 10,000-message variable-height conversation state for virtualization tests.
///
/// Alternates short 1-line prompts, multi-paragraph technical explanations, 30–50 line
/// fenced code blocks, and Markdown tables so `MessageScroller` exercises true variable
/// row heights across 10,000 items.
#[must_use]
pub fn benchmark_10k_state() -> ShaleUiState {
    let mut conv = Conversation::new("10,000-Message Virtualization Stress Test");
    let conv_id = conv.id;
    let base_time = Utc::now() - Duration::hours(12);
    conv.created_at = base_time;

    let mut tree = ConversationTree::new(conv);
    let mut parent = None;

    for i in 0..10_000usize {
        let mut msg = if i % 2 == 0 {
            Message::user(
                conv_id,
                parent,
                format!("Turn #{i}: Summarize memory ownership and zero-copy parsing trade-offs."),
            )
        } else {
            let content = match (i / 2) % 4 {
                0 => format!(
                    "Short reply #{i}: Keep buffers borrowed across frames and reuse allocations."
                ),
                1 => format!(
                    "### Multi-paragraph analysis #{i}\n\nParagraph one explains how `SumTree` indexes variable-height list items in `O(log N)` time without measuring off-screen blocks.\n\nParagraph two covers coalescing streaming chunks every `8 ms` so frame times stay below `8.3 ms` at 120 Hz."
                ),
                2 => {
                    let mut code = format!(
                        "Code sample #{i}:\n\n```rust\npub fn bench_step_{i}() -> usize {{\n"
                    );
                    for line in 0..32 {
                        code.push_str(&format!(
                            "    let v{line} = {line}usize.wrapping_mul({i});\n"
                        ));
                    }
                    code.push_str("    v0\n}\n```");
                    code
                }
                _ => format!(
                    "Metrics table #{i}:\n\n| Metric | Value | Budget | Status |\n| --- | --- | --- | --- |\n| Frame p50 | 2.1 ms | 8.3 ms | Pass |\n| RSS | 39 MB | 50 MB | Pass |\n| Row | #{i} | 10,000 | Active |"
                ),
            };
            Message::assistant(
                conv_id,
                parent,
                ProviderKind::Anthropic,
                "claude-sonnet-5-5",
                content,
                MessageStatus::Complete,
            )
        };
        msg.created_at = base_time + Duration::milliseconds((i as i64) * 50);
        if let Ok(id) = tree.insert_message(msg) {
            parent = Some(id);
        }
    }

    let summary = ConversationSummary {
        id: conv_id,
        title: tree.conversation().title.clone(),
        folder_id: None,
        pinned: true,
        preset_id: None,
        created_at: base_time,
        updated_at: Utc::now(),
        message_count: 10_000,
        preview: Some("10,000 variable-height messages".into()),
    };

    ShaleUiState {
        conversations: vec![summary],
        active_tree: Some(tree),
        ..Default::default()
    }
}

/// Builds a rich conversation fixture showcasing native GPUI LaTeX display math cards
/// and native GPUI Mermaid vector diagrams (`flowchart TD` and `sequenceDiagram`).
#[must_use]
pub fn demo_math_mermaid_state() -> ShaleUiState {
    let mut state = demo_showcase_state();
    let now = Utc::now();

    let mut conv = Conversation::new("Scaled Dot-Product Attention & Pipeline");
    conv.pinned = true;
    conv.created_at = now - Duration::minutes(12);
    conv.updated_at = now - Duration::seconds(10);
    let conv_id = conv.id;

    let mut tree = ConversationTree::new(conv);

    let mut u1 = Message::user(
        conv_id,
        None,
        "Show the scaled dot-product attention equation and a Mermaid architecture flowchart for Shale's hybrid local RAG retrieval pipeline.",
    );
    u1.created_at = now - Duration::minutes(11);
    let u1_id = tree.insert_message(u1).unwrap_or_else(|_| MessageId::new());

    let rich_reply = r#"Here is the scaled dot-product attention formulation with key dimension $d_k$ and softmax normalization:

$$
\text{Attention}(Q, K, V) = \text{softmax}\left(\frac{Q K^T}{\sqrt{d_k}}\right) V
$$

For hybrid local RAG retrieval, reciprocal rank fusion combines BM25 rank $r_1$ and cosine rank $r_2$:

$$
\text{RRF}(d) = \sum_{i=1}^{n} \frac{1}{k + r_i(d)}
$$

End-to-end local retrieval runs entirely off the UI thread:

```mermaid
flowchart LR
    Prompt([User Prompt]) --> Hybrid{Hybrid Search}
    Hybrid -->|BM25| FTS[SQLite FTS5]
    Hybrid -->|Cosine| Vec[Chunk Vectors]
    FTS --> RRF[RRF Ranker]
    Vec --> RRF
    RRF --> Cite([Cited Context])
```"#;

    let mut a1 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        rich_reply,
        MessageStatus::Complete,
    );
    a1.created_at = now - Duration::minutes(10);
    a1.usage = Some(TokenUsage {
        input_tokens: 920,
        output_tokens: 410,
        reasoning_tokens: 0,
        cached_tokens: 480,
        cache_creation_tokens: 0,
    });
    a1.latency = Some(ResponseLatency::from_metrics(152, 4_180, 410));
    let _ = tree.insert_message(a1);

    let summary = ConversationSummary {
        id: conv_id,
        title: "Scaled Dot-Product Attention & Pipeline".into(),
        folder_id: None,
        pinned: true,
        preset_id: state.active_preset_id,
        created_at: now - Duration::minutes(12),
        updated_at: now - Duration::seconds(10),
        message_count: 2,
        preview: Some("Attention(Q,K,V) equation + Hybrid RAG Mermaid flowchart".into()),
    };
    state.conversations.insert(0, summary);
    state.active_tree = Some(tree);
    state.composer_attachments.clear();
    state
}

fn sort_conversation_summaries(conversations: &mut [ConversationSummary]) {
    conversations.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_plain_copy_shows_one_message_and_no_success() {
        let mut state = ShaleUiState::default();
        let message_id = MessageId::new();
        state.set_plain_copy_result(message_id, true);
        assert_eq!(state.copied_plain_message_id, Some(message_id));
        assert!(state.notifications.is_empty());

        state.set_plain_copy_result(message_id, false);
        assert_eq!(state.copied_plain_message_id, None);
        assert_eq!(state.copied_message_id, None);
        let titles: Vec<_> = state
            .notifications
            .iter()
            .map(|t| t.title.as_str())
            .collect();
        assert_eq!(titles, ["Copied as Markdown"]);
    }

    fn sample_model(id: &str, provider_kind: ProviderKind) -> ModelInfo {
        ModelInfo {
            id: id.into(),
            display_name: id.into(),
            provider_kind,
            context_window: 128_000,
            max_output_tokens: 8_192,
            supports_vision: Some(false),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        }
    }

    fn mention_names(state: &mut ShaleUiState, draft: &str) -> Vec<String> {
        state.mention_trigger = shale_core::parse_mention_trigger(draft, draft.len());
        state
            .mention_entries()
            .into_iter()
            .filter_map(|entry| match entry {
                MentionEntry::AttachIndexedFile(file) => Some(file.relative_path),
                MentionEntry::AttachKnowledgeFolder { name, .. } => Some(name),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn mention_entries_ignore_unicode_case_and_normalization_form() {
        let mut state = ShaleUiState::default();
        let file = |relative_path: &str| IndexedFileEntry {
            folder_id: "docs".into(),
            folder_name: "Über".into(),
            relative_path: relative_path.into(),
            absolute_path: format!("docs/{relative_path}"),
            size_bytes: 1,
        };
        state.apply_core_event(CoreEvent::IndexedFilesLoaded {
            files: vec![
                file("Résumé.md"),
                file("cafe\u{301}.md"),
                file("ОТЧЁТ.md"),
                file("plain.md"),
            ],
        });
        state.knowledge_folders = vec![KnowledgeFolder {
            id: "docs".into(),
            name: "U\u{308}ber".into(),
            path: "docs".into(),
            indexed_files: 4,
            chunk_count: 4,
            semantic_chunk_count: None,
            enabled: true,
            index_report: None,
            index_state: KnowledgeIndexState::Ready,
            last_indexed_at: None,
            storage_bytes: None,
        }];

        assert_eq!(mention_names(&mut state, "@file résumé"), ["Résumé.md"]);
        assert_eq!(mention_names(&mut state, "@file café"), ["cafe\u{301}.md"]);
        assert_eq!(mention_names(&mut state, "@file отчёт"), ["ОТЧЁТ.md"]);
        assert_eq!(mention_names(&mut state, "@résumé"), ["Résumé.md"]);
        assert_eq!(mention_names(&mut state, "@file über").len(), 4);
        assert_eq!(mention_names(&mut state, "@file").len(), 4);
        assert_eq!(mention_names(&mut state, "@folder über"), ["U\u{308}ber"]);
        assert!(mention_names(&mut state, "@folder uber").is_empty());

        // A reload replaces the cached keys together with the files.
        state.apply_core_event(CoreEvent::IndexedFilesLoaded {
            files: vec![file("Ärger.md")],
        });
        assert_eq!(mention_names(&mut state, "@file ärger"), ["Ärger.md"]);
        assert!(mention_names(&mut state, "@file résumé").is_empty());
    }

    #[test]
    fn finished_index_run_shows_totals_and_names_what_changed() {
        let mut state = ShaleUiState {
            knowledge_folders: vec![KnowledgeFolder {
                id: "docs".into(),
                name: "docs".into(),
                path: "docs".into(),
                indexed_files: 3_000,
                chunk_count: 9_000,
                semantic_chunk_count: None,
                enabled: true,
                index_report: None,
                index_state: KnowledgeIndexState::Ready,
                last_indexed_at: None,
                storage_bytes: None,
            }],
            ..ShaleUiState::default()
        };
        let mut finish_run = |files_indexed, files_removed, files_skipped| {
            state.apply_core_event(CoreEvent::KnowledgeFolderIndexed {
                folder_id: "docs".into(),
                folder_name: Some("docs".into()),
                files_indexed,
                chunks_indexed: files_indexed,
                semantic_chunks_embedded: 0,
                semantic_chunks_failed: 0,
                files_skipped,
                files_removed,
                doc_count: 3_000,
                chunk_count: 9_000,
                elapsed_ms: 5,
            });
            let folder = &state.knowledge_folders[0];
            assert_eq!((folder.indexed_files, folder.chunk_count), (3_000, 9_000));
            state.notifications.last().unwrap().message.clone()
        };

        assert_eq!(finish_run(0, 0, 0), "Up to date: 3,000 files (no changes)");
        assert_eq!(
            finish_run(12, 10, 4),
            "Up to date: 3,000 files (12 updated, 10 removed, 4 could not be indexed)"
        );
    }

    #[test]
    fn format_model_count_uses_exact_singular_and_plural() {
        assert_eq!(format_model_count(0), "0 models");
        assert_eq!(format_model_count(1), "1 model");
        assert_eq!(format_model_count(2), "2 models");
        assert_eq!(format_model_count(4), "4 models");
    }

    #[test]
    fn fallback_models_updated_never_marks_ollama_detected() {
        let mut state = ShaleUiState::default();
        let ollama_cfg = state
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::Ollama)
            .cloned()
            .expect("default Ollama provider config");

        assert!(!state.local_ollama_detected);
        assert!(!state.is_local_provider_online(ProviderKind::Ollama));
        assert_eq!(state.local_provider_model_count(&ollama_cfg), 0);
        assert_eq!(
            state.provider_status_badge(&ollama_cfg),
            "Local · Not detected"
        );

        // Startup emits the static fallback catalog via ModelsUpdated; Ollama must remain offline.
        let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
            provider_id: None,
            provider: ProviderKind::Ollama,
            models: vec![sample_model("llama3.3:70b", ProviderKind::Ollama)],
        });
        assert!(!state.local_ollama_detected);
        assert!(!state.is_local_provider_online(ProviderKind::Ollama));
        assert_eq!(
            state.provider_status_badge(&ollama_cfg),
            "Local · Not detected"
        );

        // Real probe finding 1 online Ollama model marks it detected with singular "1 model".
        let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
            runtimes: vec![DiscoveredRuntimeSummary {
                preset_id: "ollama".into(),
                display_name: "Ollama".into(),
                kind: ProviderKind::Ollama,
                base_url: "http://127.0.0.1:11434".into(),
                online: true,
                models: vec![sample_model("llama3.3:70b", ProviderKind::Ollama)],
                detected_server: Some("Ollama".into()),
            }],
        });
        assert!(state.local_ollama_detected);
        assert!(state.is_local_provider_online(ProviderKind::Ollama));
        assert_eq!(state.provider_status_badge(&ollama_cfg), "Local · 1 model");

        // Probe finding 2 online models uses plural "2 models".
        let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
            runtimes: vec![DiscoveredRuntimeSummary {
                preset_id: "ollama".into(),
                display_name: "Ollama".into(),
                kind: ProviderKind::Ollama,
                base_url: "http://127.0.0.1:11434".into(),
                online: true,
                models: vec![
                    sample_model("llama3.3:70b", ProviderKind::Ollama),
                    sample_model("qwen2.5-coder:32b", ProviderKind::Ollama),
                ],
                detected_server: Some("Ollama".into()),
            }],
        });
        assert_eq!(state.provider_status_badge(&ollama_cfg), "Local · 2 models");

        // Subsequent scan when Ollama stops resets detection back to offline.
        let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
            runtimes: Vec::new(),
        });
        assert!(!state.local_ollama_detected);
        assert_eq!(
            state.provider_status_badge(&ollama_cfg),
            "Local · Not detected"
        );
    }

    #[test]
    fn volatile_secret_store_shows_session_only_badge_instead_of_keychain() {
        let mut state = ShaleUiState::default();
        let custom_id = ProviderId::new();
        let custom_cfg = ProviderConfig {
            id: custom_id,
            kind: ProviderKind::OpenAiCompatible,
            display_name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            enabled: true,
            keychain_account: "provider:groq".into(),
        };
        state.providers.push(custom_cfg.clone());
        state.configured_provider_ids.push(custom_id);
        state.models_by_provider_id.insert(
            custom_id,
            vec![
                sample_model("m1", ProviderKind::OpenAiCompatible),
                sample_model("m2", ProviderKind::OpenAiCompatible),
                sample_model("m3", ProviderKind::OpenAiCompatible),
                sample_model("m4", ProviderKind::OpenAiCompatible),
            ],
        );

        // Default persistent keychain mode
        assert_eq!(
            state.provider_status_badge(&custom_cfg),
            "Keychain · 4 models"
        );

        // Volatile memory fallback switches badge to "Session only"
        let _ = state.apply_core_event(CoreEvent::SecretStoreStatusChanged {
            volatile: true,
            reason: Some("no secret service daemon".into()),
        });
        assert!(state.secret_store_volatile);
        assert_eq!(
            state.provider_status_badge(&custom_cfg),
            "Session only · 4 models"
        );

        // Singular 1 model check in session-only mode
        state.models_by_provider_id.insert(
            custom_id,
            vec![sample_model("m1", ProviderKind::OpenAiCompatible)],
        );
        assert_eq!(
            state.provider_status_badge(&custom_cfg),
            "Session only · 1 model"
        );

        // Restoring keychain mode switches back to "Keychain · 1 model"
        let _ = state.apply_core_event(CoreEvent::SecretStoreStatusChanged {
            volatile: false,
            reason: None,
        });
        assert_eq!(
            state.provider_status_badge(&custom_cfg),
            "Keychain · 1 model"
        );
    }

    #[test]
    fn next_turn_estimate_follows_the_card_and_the_price_of_the_user() {
        let model_id = "DeepSeek-R1-Distill-Qwen-7B";
        let card = |base_url: &str, account: &str| ProviderConfig {
            base_url: base_url.into(),
            keychain_account: account.into(),
            ..ProviderConfig::for_kind(ProviderKind::OpenAiCompatible)
        };
        let local = card("http://127.0.0.1:8080/v1", "provider:llamacpp");
        let gateway = card("http://127.0.0.1:4000/v1", "provider:litellm");
        let cloud = card("https://llm.example.com/v1", "provider:custom");
        // No model list is loaded, as after a restart.
        let mut state = ShaleUiState {
            providers: vec![local.clone(), gateway.clone(), cloud.clone()],
            active_provider: ProviderKind::OpenAiCompatible,
            active_model_id: model_id.into(),
            ..ShaleUiState::loaded()
        };
        let mut estimate = |card: &ProviderConfig, prices: Vec<ProviderPrice>| {
            state.active_provider_id = Some(card.id);
            state.provider_prices = prices;
            state.estimated_next_turn_cost_usd(1_000)
        };
        assert_eq!(estimate(&local, Vec::new()), Some(0.0));
        assert_eq!(estimate(&gateway, Vec::new()), None);
        assert!(estimate(&cloud, Vec::new()).is_some_and(|usd| usd > 0.0));

        let price = ProviderPrice {
            provider_id: gateway.id,
            base_url: gateway.base_url.clone(),
            rates: shale_core::ModelPricing::new(1_000.0, 0.0),
        };
        assert_eq!(estimate(&gateway, vec![price]), Some(1.0));
    }

    #[test]
    fn secret_store_copy_helpers_reflect_keychain_and_volatile_modes() {
        let mut state = ShaleUiState::default();

        // Keychain-backed default wording
        assert!(state.empty_state_description().contains("OS keychain"));
        assert!(state.providers_settings_subtitle().contains("OS keychain"));
        let provider = ProviderConfig::for_kind(ProviderKind::OpenAi);
        assert_eq!(
            state.provider_key_storage_label(&provider),
            "Stored in OS Keychain"
        );
        assert_eq!(
            state.provider_api_key_placeholder(),
            "Enter API key (stored in OS keychain)"
        );
        assert!(
            state
                .mcp_secrets_help(McpSecretsForm::Add)
                .contains("OS keychain")
        );
        assert!(
            state
                .mcp_secrets_help(McpSecretsForm::Edit)
                .contains("OS keychain")
        );
        assert_eq!(
            state.mcp_secret_value_placeholder(McpBlankValue::New),
            "Secret value (masked)"
        );
        assert_eq!(
            state.mcp_secret_value_placeholder(McpBlankValue::KeepsSaved),
            "Leave blank to keep existing secret"
        );
        assert!(state.mcp_import_description().contains("OS keychain"));
        assert!(
            state
                .data_external_config_description()
                .contains("OS keychain")
        );

        // Transitioning to volatile triggers placeholder sync and updates all copy honestly.
        let eff = state.apply_core_event(CoreEvent::SecretStoreStatusChanged {
            volatile: true,
            reason: Some("no default keychain".into()),
        });
        assert!(eff.sync_secret_store_placeholders);
        assert!(
            state
                .empty_state_description()
                .contains("this session only")
        );
        assert!(
            state
                .empty_state_description()
                .contains("cleared on restart")
        );
        assert!(
            state
                .providers_settings_subtitle()
                .contains("this session only")
        );
        assert_eq!(state.provider_key_storage_label(&provider), "Session only");
        assert_eq!(
            state.provider_api_key_placeholder(),
            "Enter API key (session only — cleared on restart)"
        );
        assert!(
            state
                .mcp_secrets_help(McpSecretsForm::Add)
                .contains("this session only")
        );
        assert!(
            state
                .mcp_secrets_help(McpSecretsForm::Edit)
                .contains("this session only")
        );
        assert!(
            state
                .mcp_secrets_help(McpSecretsForm::Edit)
                .contains("including one in the OS keychain that Shale cannot read right now")
        );
        assert_eq!(
            state.mcp_secret_value_placeholder(McpBlankValue::New),
            "Secret value (masked, session only)"
        );
        assert_eq!(
            state.mcp_secret_value_placeholder(McpBlankValue::KeepsSaved),
            "Leave blank to keep saved secret"
        );
        assert!(state.mcp_import_description().contains("this session only"));
        assert!(
            state
                .data_external_config_description()
                .contains("this session only")
        );

        // "This session only" is not the whole truth if the keychain answers late.
        for text in [
            state.empty_state_description(),
            state.providers_settings_subtitle(),
            state.mcp_secrets_help(McpSecretsForm::Add),
            state.mcp_secrets_help(McpSecretsForm::Edit),
            state.mcp_secrets_help(McpSecretsForm::EditOtherTransport),
            state.mcp_secrets_help(McpSecretsForm::EditOtherServer),
            state.mcp_import_description(),
            state.data_external_config_description(),
        ] {
            assert!(text.ends_with(late_keychain_note!()), "{text}");
        }
        assert!(
            state
                .providers_settings_subtitle()
                .contains("cannot be read right now")
        );

        // Redundant volatile event does not re-trigger placeholder sync.
        let noop_eff = state.apply_core_event(CoreEvent::SecretStoreStatusChanged {
            volatile: true,
            reason: Some("still unavailable".into()),
        });
        assert!(!noop_eff.sync_secret_store_placeholders);

        // Restoring keychain triggers placeholder sync.
        let restore_eff = state.apply_core_event(CoreEvent::SecretStoreStatusChanged {
            volatile: false,
            reason: None,
        });
        assert!(restore_eff.sync_secret_store_placeholders);
        assert_eq!(
            state.provider_api_key_placeholder(),
            "Enter API key (stored in OS keychain)"
        );
    }

    #[test]
    fn key_kept_in_memory_beside_a_working_keychain_is_labelled_session_only() {
        let mut state = ShaleUiState::default();
        let providers: Vec<ProviderConfig> = ["Declined", "Saved"]
            .into_iter()
            .map(|name| ProviderConfig {
                display_name: name.into(),
                ..ProviderConfig::for_kind(ProviderKind::OpenAiCompatible)
            })
            .collect();
        let ids: Vec<ProviderId> = providers.iter().map(|cfg| cfg.id).collect();
        for (session_only, expected) in [
            (
                vec![ids[0]],
                ["Session only · 0 models", "Keychain · 0 models"],
            ),
            (Vec::new(), ["Keychain · 0 models", "Keychain · 0 models"]),
        ] {
            let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
                providers: providers.clone(),
                configured_keys: vec![ProviderKind::OpenAiCompatible],
                configured_provider_ids: ids.clone(),
                session_only_provider_ids: session_only,
            });
            assert!(!state.secret_store_volatile);
            let badges: Vec<String> = providers
                .iter()
                .map(|cfg| state.provider_status_badge(cfg))
                .collect();
            assert_eq!(badges, expected);
        }
    }

    #[test]
    fn find_case_insensitive_ranges_counts_multiple_occurrences_and_handles_unicode() {
        let text = "Verified once, VERIFIED twice, verified thrice.";
        let ranges = find_case_insensitive_ranges(text, "verified");
        assert_eq!(ranges.len(), 3);
        let slices: Vec<&str> = ranges.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(slices, vec!["Verified", "VERIFIED", "verified"]);

        // Non-overlapping matches
        assert_eq!(find_case_insensitive_ranges("aaaa", "aa"), vec![0..2, 2..4]);

        // Unicode case-folding that changes UTF-8 byte length ('İ' = 2 bytes -> "i\u{307}" = 3 bytes)
        let unicode = "İstanbul café ÉCLAIR — istanbul";
        let ist_ranges = find_case_insensitive_ranges(unicode, "istanbul");
        // Lowercase of 'İ' is "i\u{307}", so ASCII "istanbul" matches the second occurrence cleanly
        // and every returned range must be a valid UTF-8 boundary.
        assert_eq!(ist_ranges.len(), 1);
        assert_eq!(&unicode[ist_ranges[0].clone()], "istanbul");

        let ist_dotted = find_case_insensitive_ranges(unicode, "İSTANBUL");
        assert_eq!(ist_dotted.len(), 1);
        assert_eq!(&unicode[ist_dotted[0].clone()], "İstanbul");

        let eclair = find_case_insensitive_ranges(unicode, "éclair");
        assert_eq!(eclair.len(), 1);
        assert_eq!(&unicode[eclair[0].clone()], "ÉCLAIR");

        // Empty / whitespace query produces no matches
        assert!(find_case_insensitive_ranges(text, "   ").is_empty());
    }

    #[test]
    fn recompute_in_chat_find_matches_counts_every_occurrence_across_messages_and_reasoning() {
        let conv = Conversation::new("Find occurrence count test");
        let conv_id = conv.id;
        let m0 = Message::user(
            conv_id,
            None,
            "First verified item and second VERIFIED item.",
        );
        let mut m1 = Message::assistant(
            conv_id,
            Some(m0.id),
            ProviderKind::Anthropic,
            DEFAULT_MODEL_ID,
            "Body verified #1, verified #2, and VERIFIED #3.",
            MessageStatus::Complete,
        );
        m1.reasoning = Some("Thought step: verified in reasoning.".into());
        let m2 = Message::user(conv_id, Some(m1.id), "Final verified check.");

        let m0_id = m0.id;
        let m1_id = m1.id;
        let tree = ConversationTree::from_messages(conv, vec![m0, m1, m2])
            .expect("valid conversation tree");

        let mut state = ShaleUiState {
            active_tree: Some(tree),
            in_chat_find_open: true,
            in_chat_find_query: "verified".into(),
            ..ShaleUiState::default()
        };
        state.recompute_in_chat_find_matches();

        // 2 (m0 content) + 1 (m1 reasoning) + 3 (m1 content) + 1 (m2 content) = 7 occurrences across 3 messages
        assert_eq!(state.in_chat_find_matches.len(), 7);
        assert_eq!(state.in_chat_find_matched_rows, vec![0, 1, 2]);
        assert_eq!(
            state.in_chat_find_matches_by_message.get(&m0_id),
            Some(&(0..2))
        );
        assert_eq!(
            state.in_chat_find_matches_by_message.get(&m1_id),
            Some(&(2..6))
        );
        assert_eq!(state.in_chat_find_current, 0);
        assert_eq!(state.highlighted_message_id, Some(m0_id));

        assert_eq!(state.in_chat_find_matches[0].row_ix, 0);
        assert_eq!(
            state.in_chat_find_matches[0].field,
            InChatFindField::Content
        );
        assert_eq!(state.in_chat_find_matches[1].row_ix, 0);
        assert_eq!(
            state.in_chat_find_matches[1].field,
            InChatFindField::Content
        );
        assert!(state.in_chat_find_matches[0].end <= state.in_chat_find_matches[1].start);

        assert_eq!(state.in_chat_find_matches[2].row_ix, 1);
        assert_eq!(
            state.in_chat_find_matches[2].field,
            InChatFindField::Reasoning
        );
        assert_eq!(state.in_chat_find_matches[3].row_ix, 1);
        assert_eq!(
            state.in_chat_find_matches[3].field,
            InChatFindField::Content
        );
        assert_eq!(state.in_chat_find_matches[4].row_ix, 1);
        assert_eq!(state.in_chat_find_matches[5].row_ix, 1);
        assert_eq!(state.in_chat_find_matches[6].row_ix, 2);

        let m1_reasoning =
            state.in_chat_find_matches_for_message(m1_id, InChatFindField::Reasoning);
        assert_eq!(m1_reasoning.len(), 1);
        assert_eq!(m1_reasoning[0].0, 2);

        let m1_content = state.in_chat_find_matches_for_message(m1_id, InChatFindField::Content);
        assert_eq!(m1_content.len(), 3);
        assert_eq!(
            m1_content.iter().map(|(ix, _)| *ix).collect::<Vec<_>>(),
            vec![3, 4, 5]
        );
    }

    #[test]
    fn find_case_insensitive_ranges_matches_greek_final_sigma_and_non_ascii_fast_path() {
        // Uppercase Greek "ΟΔΟΣ" must match both "ΟΔΟΣ" and lowercase final-sigma "οδος"
        let greek = "ΟΔΟΣ και οδος και Οδος";
        let upper_query = find_case_insensitive_ranges(greek, "ΟΔΟΣ");
        let upper_slices: Vec<&str> = upper_query.iter().map(|r| &greek[r.clone()]).collect();
        assert_eq!(upper_slices, vec!["ΟΔΟΣ", "οδος", "Οδος"]);

        let lower_query = find_case_insensitive_ranges(greek, "οδος");
        let lower_slices: Vec<&str> = lower_query.iter().map(|r| &greek[r.clone()]).collect();
        assert_eq!(lower_slices, vec!["ΟΔΟΣ", "οδος", "Οδος"]);

        // Exact self-match on "ΟΔΟΣ"
        assert_eq!(
            find_case_insensitive_ranges("ΟΔΟΣ", "ΟΔΟΣ"),
            vec![0.."ΟΔΟΣ".len()]
        );
        assert_eq!(
            find_case_insensitive_ranges("οδος", "ΟΔΟΣ"),
            vec![0.."οδος".len()]
        );

        // Common LLM non-ASCII punctuation & emoji (1:1 same-byte-length fast path, no byte_map)
        let llm_text = "Here’s a summary — Verified 🦀 and VERIFIED…";
        let llm_ranges = find_case_insensitive_ranges(llm_text, "verified");
        let llm_slices: Vec<&str> = llm_ranges.iter().map(|r| &llm_text[r.clone()]).collect();
        assert_eq!(llm_slices, vec!["Verified", "VERIFIED"]);
    }

    #[test]
    fn quick_ask_defaults_to_active_model_or_first_configured_provider() {
        let mut state = ShaleUiState::loaded();
        assert_ne!(state.quick_ask.model_id, "gpt-4.1-mini");
        assert_eq!(state.quick_ask.provider, state.active_provider);
        assert_eq!(state.quick_ask.model_id, state.active_model_id);
        assert!(state.is_quick_ask_provider_missing_key());

        // Configure only an OpenAI-compatible provider while default Anthropic has no key.
        let mut compat = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        compat.display_name = "OpenRouter".into();
        let compat_id = compat.id;
        state.providers.push(compat);
        state.configured_provider_ids.push(compat_id);
        state.models_by_provider_id.insert(
            compat_id,
            vec![ModelInfo {
                id: "anthropic/claude-sonnet-4".into(),
                display_name: "Claude Sonnet 4".into(),
                provider_kind: ProviderKind::OpenAiCompatible,
                context_window: 200_000,
                max_output_tokens: 8_192,
                supports_vision: Some(true),
                supports_tools: true,
                supports_reasoning: false,
                supports_image_output: false,
                pricing: None,
            }],
        );

        state.sync_quick_ask_model();
        assert_eq!(state.quick_ask.provider_id, Some(compat_id));
        assert_eq!(state.quick_ask.provider, ProviderKind::OpenAiCompatible);
        assert_eq!(state.quick_ask.model_id, "anthropic/claude-sonnet-4");
        assert_eq!(state.quick_ask_provider_label(), "OpenRouter");
        assert!(!state.is_quick_ask_provider_missing_key());

        // Configured options must appear first in the inline picker list.
        let options = state.quick_ask_model_options();
        assert!(!options.is_empty());
        assert!(options[0].is_configured);
        assert_eq!(options[0].provider_id, Some(compat_id));
    }

    #[test]
    fn quick_ask_allows_keyless_openai_compatible_endpoint_with_base_url() {
        let mut state = ShaleUiState::loaded();
        // Default blank OpenAiCompatible (empty base_url, no key) is not ready.
        let blank_compat_id = state
            .providers
            .iter()
            .find(|c| c.kind == ProviderKind::OpenAiCompatible)
            .map(|c| c.id);
        assert!(!state.is_provider_ready(blank_compat_id, ProviderKind::OpenAiCompatible));

        // Add a keyless local/self-hosted OpenAI-compatible server (e.g., mock-server / vLLM).
        let mut local_compat = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        local_compat.display_name = "Local vLLM".into();
        local_compat.base_url = "http://127.0.0.1:18080/v1".into();
        let local_compat_id = local_compat.id;
        state.providers.push(local_compat);
        state.models_by_provider_id.insert(
            local_compat_id,
            vec![ModelInfo {
                id: "mock-model".into(),
                display_name: "Mock Model".into(),
                provider_kind: ProviderKind::OpenAiCompatible,
                context_window: 32_768,
                max_output_tokens: 4_096,
                supports_vision: Some(false),
                supports_tools: true,
                supports_reasoning: false,
                supports_image_output: false,
                pricing: None,
            }],
        );

        assert!(state.is_provider_ready(Some(local_compat_id), ProviderKind::OpenAiCompatible));
        assert!(state.is_provider_ready(None, ProviderKind::OpenAiCompatible));

        state.sync_quick_ask_model();
        assert_eq!(state.quick_ask.provider_id, Some(local_compat_id));
        assert_eq!(state.quick_ask.provider, ProviderKind::OpenAiCompatible);
        assert_eq!(state.quick_ask.model_id, "mock-model");
        assert!(!state.is_quick_ask_provider_missing_key());

        let options = state.quick_ask_model_options();
        assert!(!options.is_empty());
        assert!(options[0].is_configured);
        assert_eq!(options[0].provider_id, Some(local_compat_id));
    }

    #[test]
    fn quick_ask_syncs_after_models_updated_then_local_runtimes_discovered() {
        let mut state = ShaleUiState::loaded();
        let ollama_id = state
            .providers
            .iter()
            .find(|c| c.kind == ProviderKind::Ollama)
            .expect("default providers should include Ollama")
            .id;

        // Simulate a stale missing-key error before local discovery completes.
        state.quick_ask.error = Some(
            "Anthropic: API key is not configured. Switch models or add a key in Settings → Providers."
                .into(),
        );

        let ollama_model = ModelInfo {
            id: "llama3.2:latest".into(),
            display_name: "Llama 3.2".into(),
            provider_kind: ProviderKind::Ollama,
            context_window: 128_000,
            max_output_tokens: 4_096,
            supports_vision: Some(false),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        };

        // Engine emits ModelsUpdated BEFORE LocalRuntimesDiscovered.
        let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
            provider_id: Some(ollama_id),
            provider: ProviderKind::Ollama,
            models: vec![ollama_model.clone()],
        });
        // Ollama is not yet marked online, so Quick Ask is still on unconfigured Anthropic.
        assert_eq!(state.quick_ask.provider, ProviderKind::Anthropic);
        assert!(state.is_quick_ask_provider_missing_key());

        // Now LocalRuntimesDiscovered arrives and marks Ollama online.
        let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
            runtimes: vec![DiscoveredRuntimeSummary {
                preset_id: "ollama".into(),
                display_name: "Ollama".into(),
                kind: ProviderKind::Ollama,
                base_url: "http://localhost:11434".into(),
                online: true,
                models: vec![ollama_model],
                detected_server: Some("Ollama".into()),
            }],
        });
        assert_eq!(state.quick_ask.provider_id, Some(ollama_id));
        assert_eq!(state.quick_ask.provider, ProviderKind::Ollama);
        assert_eq!(state.quick_ask.model_id, "llama3.2:latest");
        assert!(!state.is_quick_ask_provider_missing_key());
        assert_eq!(
            state.quick_ask.error, None,
            "Stale missing-key error should clear once Quick Ask switches to an online local runtime"
        );
    }

    #[test]
    fn quick_ask_clears_stale_missing_key_error_on_providers_updated_but_preserves_other_errors() {
        let mut state = ShaleUiState::loaded();
        // User explicitly picked OpenAI in Quick Ask while it has no key.
        state.select_quick_ask_model(None, ProviderKind::OpenAi, "gpt-4.1");
        assert!(state.is_quick_ask_provider_missing_key());
        state.quick_ask.error = Some(
            "OpenAI: API key is not configured. Switch models or add a key in Settings → Providers."
                .into(),
        );

        // Adding the OpenAI key via ProvidersUpdated clears the stale missing-key error
        // even when custom_model_selected is true.
        let providers = state.providers.clone();
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers,
            configured_keys: vec![ProviderKind::OpenAi],
            configured_provider_ids: Vec::new(),
            session_only_provider_ids: Vec::new(),
        });
        assert!(!state.is_quick_ask_provider_missing_key());
        assert_eq!(state.quick_ask.error, None);

        // Non-key errors must NOT be cleared by background ModelsUpdated syncs.
        state.quick_ask.error = Some("OpenAI: rate limit exceeded".into());
        let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
            provider_id: None,
            provider: ProviderKind::OpenAi,
            models: Vec::new(),
        });
        assert_eq!(
            state.quick_ask.error.as_deref(),
            Some("OpenAI: rate limit exceeded")
        );
    }

    #[test]
    fn perf_metrics_defaults_honestly_without_hardcoded_fps_and_chip_off_by_default() {
        let perf = PerfMetrics::default();
        assert_eq!(perf.fps, None);
        assert_eq!(perf.frame_time_ms, None);
        assert_eq!(perf.p95_frame_ms, None);
        assert_eq!(perf.fps_label(), "--");
        assert_eq!(perf.rss_label(), "-- MB");
        assert_eq!(perf.summary_label(), "Performance: -- MB · --");

        assert!(!ShaleUiState::default().show_perf_chip);
        assert!(!demo_showcase_state().show_perf_chip);
        assert!(!AppPreferences::default().show_perf_chip);
    }

    #[test]
    fn frame_timing_tracker_measures_rolling_fps_and_p95_and_ignores_stale_gaps() {
        let mut tracker = FrameTimingTracker::new();
        assert_eq!(tracker.snapshot(), (None, None, None));

        let t0 = std::time::Instant::now();
        // First timestamp only sets the baseline; no interval yet.
        assert!(!tracker.record_frame_at(t0));
        assert_eq!(tracker.sample_count(), 0);
        assert_eq!(tracker.snapshot(), (None, None, None));

        // 19 frames at 16ms (~62.5 fps) + 1 slow frame at 50ms -> 20 samples.
        let mut cur = t0;
        for _ in 0..19 {
            cur += std::time::Duration::from_millis(16);
            assert!(tracker.record_frame_at(cur));
        }
        cur += std::time::Duration::from_millis(50);
        assert!(tracker.record_frame_at(cur));
        assert_eq!(tracker.sample_count(), 20);

        let (fps, avg_ms, p95_ms) = tracker.snapshot();
        let expected_avg = (19.0 * 16.0 + 50.0) / 20.0; // 17.7 ms
        assert!((avg_ms.unwrap() - expected_avg).abs() < 0.05);
        assert!((fps.unwrap() - (1000.0 / expected_avg)).abs() < 0.2);
        // 95th percentile of 20 samples: ceil(20 * 0.95) - 1 = 18 -> 19th sorted element (16ms)
        assert!((p95_ms.unwrap() - 16.0).abs() < 0.05);

        // Huge suspend/idle gap (> 2s) and zero-duration tick are ignored.
        cur += std::time::Duration::from_secs(5);
        assert!(!tracker.record_frame_at(cur));
        assert!(!tracker.record_frame_at(cur));
        assert_eq!(tracker.sample_count(), 20);

        // Rolling window caps at 60 samples and evicts old intervals.
        for _ in 0..60 {
            cur += std::time::Duration::from_millis(10);
            assert!(tracker.record_frame_at(cur));
        }
        assert_eq!(tracker.sample_count(), 60);
        let (fps, avg_ms, p95_ms) = tracker.snapshot();
        assert!((fps.unwrap() - 100.0).abs() < 0.5);
        assert!((avg_ms.unwrap() - 10.0).abs() < 0.05);
        assert!((p95_ms.unwrap() - 10.0).abs() < 0.05);

        // Publishing throttle allows immediate first publish, then respects min_interval.
        assert!(tracker.should_publish(cur, std::time::Duration::from_millis(250)));
        assert!(!tracker.should_publish(
            cur + std::time::Duration::from_millis(100),
            std::time::Duration::from_millis(250),
        ));
        assert!(tracker.should_publish(
            cur + std::time::Duration::from_millis(250),
            std::time::Duration::from_millis(250),
        ));

        // Reset clears all samples cleanly.
        tracker.reset();
        assert_eq!(tracker.sample_count(), 0);
        assert_eq!(tracker.snapshot(), (None, None, None));
    }

    #[test]
    fn quick_ask_open_is_orthogonal_to_workspace_mode_and_inspector() {
        let mut state = ShaleUiState::default();
        assert!(!state.quick_ask_open);
        assert_eq!(state.mode, AppMode::Chat);
        assert!(state.inspector_collapsed);

        for mode in [AppMode::Chat, AppMode::Arena, AppMode::Settings] {
            state.mode = mode;
            state.quick_ask_open = true;
            assert_eq!(state.mode, mode);
            assert!(state.quick_ask_open);
            assert!(state.inspector_collapsed);
            state.quick_ask_open = false;
            assert_eq!(state.mode, mode);
        }
    }

    #[test]
    fn toast_auto_dismiss_durations_and_hover_pause() {
        let mut state = ShaleUiState::default();
        state.push_notification(NotificationLevel::Success, "Saved", "Settings saved");
        state.push_notification(NotificationLevel::Warning, "Rate limit", "Slow down");
        state.push_notification(NotificationLevel::Error, "Stream error", "HTTP 503");

        assert_eq!(state.notifications.len(), 3);
        let success_id = state.notifications[0].id;
        assert_eq!(
            state.notifications[0].remaining_ms,
            Some(TOAST_INFO_DURATION_MS)
        );
        assert_eq!(
            state.notifications[1].remaining_ms,
            Some(TOAST_WARNING_DURATION_MS)
        );
        assert_eq!(
            state.notifications[2].remaining_ms,
            Some(TOAST_ERROR_DURATION_MS)
        );

        // Pause the Success toast (simulating pointer hover).
        assert!(state.set_notification_paused(success_id, true));
        assert!(!state.advance_notification_timers(4_000));
        // Success was paused so it remains with full 4_000ms; Warning & Error ticked down.
        assert_eq!(state.notifications.len(), 3);
        assert_eq!(state.notifications[0].remaining_ms, Some(4_000));
        assert_eq!(state.notifications[1].remaining_ms, Some(4_000));
        assert_eq!(state.notifications[2].remaining_ms, Some(11_000));

        // Unpause Success and advance 4_000ms -> both Success and Warning expire; Error remains.
        assert!(state.set_notification_paused(success_id, false));
        assert!(state.advance_notification_timers(4_000));
        assert_eq!(state.notifications.len(), 1);
        assert_eq!(state.notifications[0].title, "Stream error");
        assert_eq!(state.notifications[0].remaining_ms, Some(7_000));

        // Advance remaining 7_000ms -> Error expires and stack is empty.
        assert!(state.advance_notification_timers(7_000));
        assert!(state.notifications.is_empty());
        assert!(!state.has_expiring_notifications());
    }

    #[test]
    fn import_progress_updates_one_toast_and_never_removes_an_error() {
        let notify = |state: &mut ShaleUiState, level, title: &str, message: &str| {
            let _ = state.apply_core_event(CoreEvent::Notification {
                level,
                title: title.to_owned(),
                message: message.to_owned(),
            });
        };
        let titles = |state: &ShaleUiState| -> Vec<String> {
            state
                .notifications
                .iter()
                .map(|t| t.title.clone())
                .collect()
        };
        let progress = "Importing ChatGPT Export";
        let mut state = ShaleUiState::default();
        notify(&mut state, NotificationLevel::Error, "Stream error", "503");
        for count in 1..=5 {
            let message = format!("Imported {count}");
            notify(&mut state, NotificationLevel::Info, progress, &message);
        }
        assert_eq!(titles(&state), ["Stream error", progress]);
        assert_eq!(state.notifications[1].message, "Imported 5");

        // The result replaces the progress and stays as long as any other error.
        notify(&mut state, NotificationLevel::Error, "Import Failed", "x");
        assert_eq!(titles(&state), ["Stream error", "Import Failed"]);
        assert_eq!(state.notifications[1].key, None);
        assert_eq!(
            state.notifications[1].remaining_ms,
            Some(TOAST_ERROR_DURATION_MS)
        );

        // With a full stack, progress takes the place of a plain notice only.
        notify(&mut state, NotificationLevel::Success, "Saved", "ok");
        notify(&mut state, NotificationLevel::Info, progress, "Imported 1");
        assert_eq!(titles(&state), ["Stream error", "Import Failed", progress]);
        let _ = state.dismiss_notification(state.notifications[2].id);
        notify(&mut state, NotificationLevel::Warning, "Budget", "80%");
        notify(&mut state, NotificationLevel::Info, progress, "Imported 2");
        assert_eq!(titles(&state), ["Stream error", "Import Failed", "Budget"]);
    }

    #[test]
    fn startup_notices_stay_until_dismissed_and_report_the_dismissal() {
        let mut state = ShaleUiState::default();
        state.push_startup_notice(
            Some("legacy-database:old.db"),
            NotificationLevel::Warning,
            "Older Database Found",
            "old.db",
        );
        state.push_startup_notice(None, NotificationLevel::Info, "Database Moved", "new.db");
        // Neither time nor a burst of other toasts may remove them.
        for index in 0..5 {
            state.push_notification(NotificationLevel::Error, "Stream error", index.to_string());
        }
        assert_eq!(state.notifications.len(), 3);
        assert!(state.advance_notification_timers(u64::MAX));
        let ids: Vec<u64> = state.notifications.iter().map(|toast| toast.id).collect();
        assert_eq!(ids.len(), 2);

        assert!(matches!(
            state.dismiss_notification(ids[0]),
            Some(AppCommand::AcknowledgeStartupNotice { id }) if id == "legacy-database:old.db"
        ));
        assert!(state.dismiss_notification(ids[1]).is_none());
        assert!(state.notifications.is_empty());
    }

    #[test]
    fn toast_coalescing_deduplicates_identical_toasts_and_increments_count() {
        let mut state = ShaleUiState::default();
        for _ in 0..4 {
            state.push_notification(
                NotificationLevel::Error,
                "Stream error",
                "API key is not configured",
            );
        }
        assert_eq!(state.notifications.len(), 1);
        assert_eq!(state.notifications[0].count, 4);
        assert_eq!(
            state.notifications[0].remaining_ms,
            Some(TOAST_ERROR_DURATION_MS)
        );

        // Distinct messages remain separate toasts.
        state.push_notification(NotificationLevel::Error, "Stream error", "HTTP 502");
        assert_eq!(state.notifications.len(), 2);
        assert_eq!(state.notifications[0].count, 4);
        assert_eq!(state.notifications[1].count, 1);

        // Coalescing a paused toast moves it to the end and resets paused = false.
        let first_id = state.notifications[0].id;
        assert!(state.set_notification_paused(first_id, true));
        assert!(state.notifications[0].paused);
        state.push_notification(
            NotificationLevel::Error,
            "Stream error",
            "API key is not configured",
        );
        assert_eq!(state.notifications.len(), 2);
        assert_eq!(state.notifications[1].id, first_id);
        assert_eq!(state.notifications[1].count, 5);
        assert!(
            !state.notifications[1].paused,
            "coalescing must reset paused so a reordered toast never stays stuck"
        );
    }

    #[test]
    fn refresh_models_progress_toast_resolves_on_models_updated_and_on_error() {
        let mut state = ShaleUiState::default();
        let provider_cfg = state
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::OpenAi)
            .cloned()
            .expect("default providers include OpenAI");

        // Startup ModelsUpdated without an active refresh toast must NOT push a toast.
        let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
            provider_id: Some(provider_cfg.id),
            provider: ProviderKind::OpenAi,
            models: Vec::new(),
        });
        assert!(state.notifications.is_empty());

        // Clicking Models pushes a keyed progress toast.
        let key = ShaleUiState::refresh_models_toast_key(provider_cfg.id);
        state.upsert_keyed_notification(
            key.clone(),
            NotificationLevel::Info,
            "Refreshing models",
            format!("Querying {} catalog", provider_cfg.display_name),
            Some(TOAST_PROGRESS_DURATION_MS),
        );
        assert_eq!(state.notifications.len(), 1);
        assert_eq!(state.notifications[0].title, "Refreshing models");

        // ModelsUpdated replaces the progress toast in place with a Success toast.
        let sample_models: Vec<ModelInfo> = (0..4)
            .map(|idx| ModelInfo {
                id: format!("model-{idx}"),
                display_name: format!("Model {idx}"),
                provider_kind: ProviderKind::OpenAi,
                context_window: 128_000,
                max_output_tokens: 4_096,
                supports_vision: Some(false),
                supports_tools: true,
                supports_reasoning: false,
                supports_image_output: false,
                pricing: None,
            })
            .collect();
        let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
            provider_id: Some(provider_cfg.id),
            provider: ProviderKind::OpenAi,
            models: sample_models,
        });
        assert_eq!(state.notifications.len(), 1);
        assert_eq!(state.notifications[0].level, NotificationLevel::Success);
        assert_eq!(state.notifications[0].title, "Models refreshed");
        assert!(state.notifications[0].message.contains("4 models"));
        assert_eq!(state.notifications[0].key, None);
        assert_eq!(
            state.notifications[0].remaining_ms,
            Some(TOAST_INFO_DURATION_MS)
        );

        // Now test refresh failure replacing the progress toast cleanly.
        state.notifications.clear();
        state.upsert_keyed_notification(
            key,
            NotificationLevel::Info,
            "Refreshing models",
            format!("Querying {} catalog", provider_cfg.display_name),
            Some(TOAST_PROGRESS_DURATION_MS),
        );
        let _ = state.apply_core_event(CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title: format!("{} Model Refresh Failed", provider_cfg.display_name),
            message: "HTTP 401 Unauthorized".into(),
        });
        assert_eq!(state.notifications.len(), 1);
        assert_eq!(state.notifications[0].level, NotificationLevel::Warning);
        assert_eq!(
            state.notifications[0].title,
            format!("{} Model Refresh Failed", provider_cfg.display_name)
        );
        assert_eq!(state.notifications[0].key, None);
    }

    #[test]
    fn select_preset_slot_supports_slots_6_through_9() {
        let mut state = ShaleUiState::loaded();
        let mut ids = Vec::new();
        for slot in 6..=9u8 {
            let id = PresetId::new();
            state.presets.push(AssistantPreset {
                id,
                name: format!("Custom Preset {slot}"),
                description: format!("Slot {slot} persona"),
                icon: "bot".into(),
                system_prompt: format!("System prompt for slot {slot}"),
                default_provider: Some(ProviderKind::OpenAi),
                default_instance: None,
                default_model: Some(format!("gpt-slot-{slot}")),
                default_params: ModelParams::default(),
                enabled_mcp_servers: Vec::new(),
                hotkey_slot: Some(slot),
            });
            ids.push((slot, id));
        }

        for (slot, expected_id) in ids {
            let selected = state.select_preset_slot(slot);
            assert_eq!(selected, Some(expected_id));
            assert_eq!(state.active_preset_id, Some(expected_id));
            assert_eq!(state.active_model_id, format!("gpt-slot-{slot}"));
        }

        assert_eq!(state.select_preset_slot(10), None);
    }

    #[test]
    fn responsive_inspector_auto_collapses_below_breakpoint_and_respects_manual_toggles() {
        let mut state = ShaleUiState::default();
        // Inspector is hidden by default across all viewports.
        assert!(state.inspector_collapsed);
        assert!(state.effective_inspector_collapsed_for_width(1440.0));
        assert!(state.effective_inspector_collapsed_for_width(1024.0));

        // Opening while wide should NOT pin the inspector open for narrow widths.
        state.toggle_inspector_for_width(1440.0);
        assert!(!state.inspector_collapsed);
        assert!(!state.inspector_user_pinned_open);
        assert!(!state.effective_inspector_collapsed_for_width(1440.0));
        assert!(state.effective_inspector_collapsed_for_width(1024.0));

        // Closing and re-opening while wide keeps narrow auto-collapse intact.
        state.toggle_inspector_for_width(1440.0);
        assert!(state.inspector_collapsed);
        assert!(state.effective_inspector_collapsed_for_width(1440.0));
        assert!(state.effective_inspector_collapsed_for_width(1024.0));

        state.toggle_inspector_for_width(1440.0);
        assert!(!state.inspector_collapsed);
        assert!(!state.inspector_user_pinned_open);
        assert!(!state.effective_inspector_collapsed_for_width(1440.0));
        assert!(state.effective_inspector_collapsed_for_width(1024.0));

        // Manually opening while narrow pins it open across narrow resizes.
        state.toggle_inspector_for_width(1024.0);
        assert!(!state.inspector_collapsed);
        assert!(state.inspector_user_pinned_open);
        assert!(!state.effective_inspector_collapsed_for_width(1024.0));
        assert!(!state.effective_inspector_collapsed_for_width(900.0));

        // Widening past the breakpoint clears the narrow pin so shrinking again auto-hides.
        state.sync_responsive_inspector_for_width(1440.0);
        assert!(!state.inspector_user_pinned_open);
        assert!(!state.effective_inspector_collapsed_for_width(1440.0));
        assert!(state.effective_inspector_collapsed_for_width(1024.0));

        // Manually closing while wide stays closed across narrow and wide resizes.
        state.toggle_inspector_for_width(1440.0);
        state.sync_responsive_inspector_for_width(1024.0);
        state.sync_responsive_inspector_for_width(1440.0);
        assert!(state.effective_inspector_collapsed_for_width(1024.0));
        assert!(state.effective_inspector_collapsed_for_width(1440.0));
    }

    #[test]
    fn format_branch_preview_strips_markdown_syntax_and_truncates() {
        assert_eq!(
            format_branch_preview("### Variable-Height Virtualized List", 64),
            "Variable-Height Virtualized List"
        );
        assert_eq!(
            format_branch_preview(
                "> **Bold** *italic* `code` and [Shale](https://example.com)",
                64
            ),
            "Bold italic code and Shale"
        );
        assert_eq!(
            format_branch_preview("- ~~struck~~ ![diagram](img.png)\nsecond line", 64),
            "struck diagram second line"
        );
        assert_eq!(
            format_branch_preview("### Heading with a very long title", 12),
            "Heading with…"
        );
    }

    #[test]
    fn model_picker_groups_by_provider_and_prioritizes_configured_and_local_online() {
        let mut state = ShaleUiState::default();
        let anthropic_id = state
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::Anthropic)
            .map(|p| p.id)
            .expect("Anthropic provider");
        let ollama_id = state
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::Ollama)
            .map(|p| p.id)
            .expect("Ollama provider");

        let providers = state.providers.clone();
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers,
            configured_keys: vec![ProviderKind::Anthropic],
            configured_provider_ids: vec![anthropic_id],
            session_only_provider_ids: Vec::new(),
        });
        let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
            runtimes: vec![DiscoveredRuntimeSummary {
                preset_id: "ollama".into(),
                display_name: "Ollama".into(),
                kind: ProviderKind::Ollama,
                base_url: "http://127.0.0.1:11434".into(),
                online: true,
                models: vec![sample_model("llama3.3:70b", ProviderKind::Ollama)],
                detected_server: Some("Ollama".into()),
            }],
        });

        let options = state.model_picker_options();
        assert!(!options.is_empty());

        // Configured / online-local options must appear before unconfigured / offline ones.
        let first_unready = options
            .iter()
            .position(|o| !o.is_configured)
            .expect("unconfigured models present");
        assert!(
            options[..first_unready].iter().all(|o| o.is_configured),
            "configured/online models must precede unconfigured models"
        );
        assert!(
            options[first_unready..].iter().all(|o| !o.is_configured),
            "all unconfigured models must stay grouped after ready ones"
        );

        // Provider groups must be strictly contiguous (no provider header repeated).
        let mut seen_groups: HashSet<(Option<ProviderId>, ProviderKind, String)> = HashSet::new();
        let mut prev_group: Option<(Option<ProviderId>, ProviderKind, String)> = None;
        for opt in &options {
            let group = (opt.provider_id, opt.provider, opt.provider_label.clone());
            if prev_group.as_ref() != Some(&group) {
                assert!(
                    seen_groups.insert(group.clone()),
                    "provider group {group:?} was split across multiple sections"
                );
                prev_group = Some(group);
            }
        }

        // Verify readiness status labels.
        let anthropic_opt = options
            .iter()
            .find(|o| o.provider_id == Some(anthropic_id))
            .expect("Anthropic model");
        assert_eq!(anthropic_opt.status_label, "Configured");
        let ollama_opt = options
            .iter()
            .find(|o| o.provider_id == Some(ollama_id))
            .expect("Ollama model");
        assert_eq!(ollama_opt.status_label, "Local · Online");
        let openai_opt = options
            .iter()
            .find(|o| o.provider == ProviderKind::OpenAi)
            .expect("OpenAI model");
        assert_eq!(openai_opt.status_label, "No key");

        // Filtering matches provider, model ID, and status tokens.
        let ollama_filtered = state.filtered_model_picker_options("local online");
        assert!(!ollama_filtered.is_empty());
        assert!(
            ollama_filtered
                .iter()
                .all(|o| o.provider == ProviderKind::Ollama && o.is_configured)
        );
    }

    #[test]
    fn arena_default_targets_use_configured_and_local_providers_not_four_hardcoded() {
        let mut state = ShaleUiState::default();
        // Fresh unconfigured install: 2 default catalog slots, not 4 hardcoded providers.
        assert_eq!(state.arena_slots.len(), MIN_ARENA_COLUMNS);

        // Configure only Anthropic + online local Ollama.
        let anthropic_id = state
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::Anthropic)
            .map(|p| p.id)
            .expect("Anthropic provider");
        let providers = state.providers.clone();
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers,
            configured_keys: vec![ProviderKind::Anthropic],
            configured_provider_ids: vec![anthropic_id],
            session_only_provider_ids: Vec::new(),
        });
        let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
            runtimes: vec![DiscoveredRuntimeSummary {
                preset_id: "ollama".into(),
                display_name: "Ollama".into(),
                kind: ProviderKind::Ollama,
                base_url: "http://127.0.0.1:11434".into(),
                online: true,
                models: vec![sample_model("qwen2.5-coder:32b", ProviderKind::Ollama)],
                detected_server: Some("Ollama".into()),
            }],
        });

        let targets = state.resolved_arena_targets();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].provider_kind, ProviderKind::Anthropic);
        assert_eq!(targets[1].provider_kind, ProviderKind::Ollama);
        assert_eq!(targets[1].model_id, "qwen2.5-coder:32b");

        // With only 1 configured cloud provider (no online local runtimes), both default slots
        // come from that configured provider rather than targeting unconfigured providers.
        let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
            runtimes: Vec::new(),
        });
        let single_provider_targets = state.resolved_arena_targets();
        assert_eq!(single_provider_targets.len(), MIN_ARENA_COLUMNS);
        assert!(
            single_provider_targets
                .iter()
                .all(|t| t.provider_kind == ProviderKind::Anthropic),
            "expected all default Arena targets to use configured Anthropic, got {single_provider_targets:?}"
        );
    }

    fn code_reviewer_preset() -> AssistantPreset {
        builtin_presets()
            .into_iter()
            .find(|p| p.name == "Code Reviewer")
            .expect("built-in Code Reviewer preset")
    }

    #[test]
    fn resolved_arena_targets_carry_active_preset_prompt_and_params() {
        let mut state = ShaleUiState::loaded();
        let preset = code_reviewer_preset();

        // Slots already exist when the preset is selected, so the change must still reach them.
        assert!(!state.arena_slots.is_empty());
        state.apply_preset(&preset);
        assert!(state.add_arena_slot());
        let targets = state.resolved_arena_targets();
        assert_eq!(targets.len(), 3);
        for target in &targets {
            assert_eq!(
                target.params.system_prompt.as_deref(),
                Some(preset.system_prompt.as_str())
            );
            assert_eq!(target.params.temperature, preset.default_params.temperature);
            assert_eq!(
                target.params.reasoning_effort,
                preset.default_params.reasoning_effort
            );
        }
        assert!(
            state
                .arena_params_label(0, &targets[0].params)
                .starts_with("Code Reviewer · ")
        );

        // After a restart only the preset id may be restored; its prompt still applies.
        state.model_params.system_prompt = None;
        assert_eq!(
            state.resolved_arena_targets()[0]
                .params
                .system_prompt
                .as_deref(),
            Some(preset.system_prompt.as_str())
        );
    }

    #[test]
    fn completed_arena_session_reruns_with_the_newly_selected_preset() {
        let mut state = ShaleUiState::loaded();
        let columns = state
            .resolved_arena_targets()
            .into_iter()
            .map(|t| ArenaColumn::new(t.provider_kind, t.model_id, t.params))
            .collect();
        let mut session = ArenaSession::new("Who are you?", columns).expect("valid session");
        for col in &mut session.columns {
            col.status = MessageStatus::Complete;
        }
        state.apply_core_event(CoreEvent::ArenaStarted {
            window_id: state.window_id,
            session: Box::new(session),
        });

        let preset = code_reviewer_preset();
        state.apply_preset(&preset);
        for target in state.resolved_arena_targets() {
            assert_eq!(
                target.params.system_prompt.as_deref(),
                Some(preset.system_prompt.as_str())
            );
        }
    }

    #[test]
    fn arena_param_override_follows_its_column_and_can_be_reset() {
        let mut state = ShaleUiState::loaded();
        assert!(state.add_arena_slot());
        let custom = ModelParams {
            temperature: Some(1.5),
            system_prompt: Some("Answer as a pirate.".into()),
            ..ModelParams::default()
        };
        assert!(!state.set_arena_param_override(3, Some(custom.clone())));
        assert!(state.set_arena_param_override(1, Some(custom.clone())));
        let targets = state.resolved_arena_targets();
        assert_eq!(targets[1].params, custom);
        assert_eq!(targets[0].params, state.inherited_arena_params());
        assert_eq!(targets[2].params, state.inherited_arena_params());

        // Removing an earlier column shifts the override along with its model.
        let overridden_model = targets[1].model_id.clone();
        assert!(state.remove_arena_slot(0));
        let targets = state.resolved_arena_targets();
        assert_eq!(targets[0].model_id, overridden_model);
        assert_eq!(targets[0].params, custom);
        assert!(state.arena_param_override(1).is_none());

        assert!(state.set_arena_param_override(0, None));
        assert_eq!(
            state.resolved_arena_targets()[0].params,
            state.inherited_arena_params()
        );
    }

    #[test]
    fn reopened_arena_session_keeps_its_params_and_deleting_it_keeps_the_columns() {
        let mut state = ShaleUiState {
            mode: AppMode::Arena,
            ..ShaleUiState::default()
        };
        let recorded = ModelParams {
            system_prompt: Some("Recorded prompt.".into()),
            ..ModelParams::default()
        };
        let mut session = ArenaSession::new(
            "Old question",
            vec![
                ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", recorded.clone()),
                ArenaColumn::new(
                    ProviderKind::Google,
                    "gemini-2.5-pro",
                    state.inherited_arena_params(),
                ),
            ],
        )
        .expect("valid session");
        for col in &mut session.columns {
            col.status = MessageStatus::Complete;
        }
        session.winner = Some(1);
        let id = session.id;

        // Another window asked for this one. An old request of this window is still open,
        // because the engine had refused it while the run was live.
        state.arena_history.pending_reopen = Some(id);
        state.apply_core_event(CoreEvent::ArenaSessionLoaded {
            window_id: WindowId::new(),
            session: Box::new(session.clone()),
            context_message_count: None,
        });
        assert!(state.arena_session.is_none());

        state.arena_history.open = true;
        state.arena_history.pending_reopen = Some(id);
        state.apply_core_event(CoreEvent::ArenaSessionsListed {
            window_id: state.window_id,
            sessions: vec![ArenaSessionSummary::new(&session, false)],
            has_more: false,
        });
        state.apply_core_event(CoreEvent::ArenaSessionLoaded {
            window_id: state.window_id,
            session: Box::new(session),
            context_message_count: None,
        });
        assert!(!state.arena_history.open);
        assert_eq!(state.arena_session.as_ref().unwrap().winner, Some(1));
        let targets = state.resolved_arena_targets();
        assert_eq!(targets[0].params, recorded);
        assert!(state.arena_param_override(1).is_none());

        state.apply_core_event(CoreEvent::ArenaSessionDeleted { session_id: id });
        assert!(state.arena_session.is_none());
        assert_eq!(state.arena_history.sessions.as_deref(), Some(&[][..]));
        assert_eq!(state.resolved_arena_targets(), targets);
    }

    #[test]
    fn arena_slot_add_remove_and_model_selection_enforce_bounds() {
        let mut state = ShaleUiState::loaded();
        let anthropic_id = state
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::Anthropic)
            .map(|p| p.id)
            .expect("Anthropic provider");
        let google_id = state
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::Google)
            .map(|p| p.id)
            .expect("Google provider");
        let providers = state.providers.clone();
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers,
            configured_keys: vec![ProviderKind::Anthropic, ProviderKind::Google],
            configured_provider_ids: vec![anthropic_id, google_id],
            session_only_provider_ids: Vec::new(),
        });

        assert_eq!(state.arena_slots.len(), 2);
        // Cannot remove below MIN_ARENA_COLUMNS (2).
        assert!(!state.remove_arena_slot(0));
        assert_eq!(state.arena_slots.len(), 2);

        // Add up to MAX_ARENA_COLUMNS (4); added models should come from configured providers,
        // not hardcoded `o4-mini`.
        assert!(state.add_arena_slot());
        assert_eq!(state.arena_slots.len(), 3);
        assert_ne!(state.arena_slots[2].model_id, "o4-mini");
        assert!(matches!(
            state.arena_slots[2].provider_kind,
            ProviderKind::Anthropic | ProviderKind::Google
        ));

        assert!(state.add_arena_slot());
        assert_eq!(state.arena_slots.len(), MAX_ARENA_COLUMNS);
        // Cannot exceed MAX_ARENA_COLUMNS.
        assert!(!state.add_arena_slot());
        assert_eq!(state.arena_slots.len(), MAX_ARENA_COLUMNS);

        // Selecting a model for slot 1 updates arena_slots and resolved_arena_targets.
        assert!(state.set_arena_slot_model(
            1,
            Some(google_id),
            ProviderKind::Google,
            "gemini-2.5-pro"
        ));
        let targets = state.resolved_arena_targets();
        assert_eq!(targets[1].provider_kind, ProviderKind::Google);
        assert_eq!(targets[1].model_id, "gemini-2.5-pro");

        // Removing a column shrinks back down to 2, then stops at MIN_ARENA_COLUMNS.
        assert!(state.remove_arena_slot(3));
        assert!(state.remove_arena_slot(2));
        assert_eq!(state.arena_slots.len(), MIN_ARENA_COLUMNS);
        assert!(!state.remove_arena_slot(1));
    }

    #[test]
    fn model_picker_and_arena_defaults_treat_online_openai_compatible_runtime_as_ready() {
        let mut state = ShaleUiState::loaded();
        // Default blank OpenAI-Compatible config exists (empty base_url, no key).
        let blank_compat_id = state
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::OpenAiCompatible && p.base_url.trim().is_empty())
            .map(|p| p.id)
            .expect("default blank OpenAI-Compatible provider");
        let anthropic_id = state
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::Anthropic)
            .map(|p| p.id)
            .expect("Anthropic provider");

        let providers = state.providers.clone();
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers,
            configured_keys: vec![ProviderKind::Anthropic],
            configured_provider_ids: vec![anthropic_id],
            session_only_provider_ids: Vec::new(),
        });
        let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
            runtimes: vec![DiscoveredRuntimeSummary {
                preset_id: "vllm".into(),
                display_name: "vLLM".into(),
                kind: ProviderKind::OpenAiCompatible,
                base_url: "http://127.0.0.1:8000/v1".into(),
                online: true,
                models: vec![sample_model(
                    "meta-llama/Llama-3.3-70B-Instruct",
                    ProviderKind::OpenAiCompatible,
                )],
                detected_server: Some("vLLM".into()),
            }],
        });

        let options = state.model_picker_options();
        let vllm_opt = options
            .iter()
            .find(|o| o.model_id == "meta-llama/Llama-3.3-70B-Instruct")
            .expect("vLLM model must appear in model picker options");
        // Must NOT match the blank default OpenAI-Compatible config or be labeled "No key".
        assert_ne!(vllm_opt.provider_id, Some(blank_compat_id));
        assert_eq!(vllm_opt.provider_id, None);
        assert_eq!(vllm_opt.provider_label, "vLLM");
        assert!(vllm_opt.is_configured);
        assert_eq!(vllm_opt.status_label, "Local · Online");

        // Must be sorted in the ready section before unconfigured cloud providers.
        let vllm_pos = options
            .iter()
            .position(|o| o.model_id == "meta-llama/Llama-3.3-70B-Instruct")
            .expect("vLLM position");
        let first_unready = options
            .iter()
            .position(|o| !o.is_configured)
            .expect("unconfigured models present");
        assert!(
            vllm_pos < first_unready,
            "online vLLM runtime must sort in ready section before unconfigured providers"
        );

        // Without a provider card it cannot be used yet, so it must not take a default column:
        // Run would fail for a user who chose nothing wrong.
        let targets = state.default_arena_targets();
        assert_eq!(targets.len(), 2);
        assert!(
            targets
                .iter()
                .all(|t| t.provider_kind == ProviderKind::Anthropic),
            "a runtime without a card must stay out of default_arena_targets(), got {targets:?}"
        );

        // When a matching OpenAiCompatible provider config with normalized base_url exists,
        // the discovered runtime binds to that provider's ID and label.
        let mut vllm_cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        vllm_cfg.display_name = "My Local vLLM".into();
        vllm_cfg.base_url = "http://127.0.0.1:8000/v1/".into();
        vllm_cfg.enabled = true;
        let vllm_cfg_id = vllm_cfg.id;
        let mut updated_providers = state.providers.clone();
        updated_providers.push(vllm_cfg);
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers: updated_providers,
            configured_keys: vec![ProviderKind::Anthropic],
            configured_provider_ids: vec![anthropic_id],
            session_only_provider_ids: Vec::new(),
        });
        let options_matched = state.model_picker_options();
        let matched_opt = options_matched
            .iter()
            .find(|o| o.model_id == "meta-llama/Llama-3.3-70B-Instruct")
            .expect("matched vLLM option");
        assert_eq!(matched_opt.provider_id, Some(vllm_cfg_id));
        assert_eq!(matched_opt.provider_label, "My Local vLLM");
        assert!(matched_opt.is_configured);
        assert_eq!(matched_opt.status_label, "Local · Online");
        // With a card it can be used, so it is included alongside Anthropic.
        assert!(
            state
                .default_arena_targets()
                .iter()
                .any(|t| t.provider_id == Some(vllm_cfg_id))
        );
    }

    #[test]
    fn arena_slot_mutations_are_blocked_while_streaming_and_reset_completed_session_cleanly() {
        let mut state = ShaleUiState::loaded();
        let columns = vec![
            ArenaColumn::new(
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                ModelParams::default(),
            ),
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
            ArenaColumn::new(
                ProviderKind::Google,
                "gemini-2.5-pro",
                ModelParams::default(),
            ),
        ];
        let mut session =
            ArenaSession::new("Compare Rust vs Go", columns).expect("valid arena session");
        session.columns[0].status = MessageStatus::Streaming;
        session.columns[1].status = MessageStatus::Streaming;
        session.columns[2].status = MessageStatus::Pending;
        let session_id = session.id;
        let _ = state.apply_core_event(CoreEvent::ArenaStarted {
            window_id: state.window_id,
            session: Box::new(session),
        });
        assert!(state.is_arena_streaming());

        // While streaming, removing, adding, or changing column models must be rejected so
        // backend ArenaDelta / ArenaColumnFinished column indices never shift.
        assert!(!state.remove_arena_slot(0));
        assert!(!state.add_arena_slot());
        assert!(!state.set_arena_slot_model(
            1,
            None,
            ProviderKind::Anthropic,
            "claude-opus-4-20250514"
        ));
        assert_eq!(
            state.arena_session.as_ref().unwrap().columns.len(),
            3,
            "streaming session column count must remain unchanged"
        );

        // Backend deltas for indices 0, 1, 2 still land on the original columns.
        let _ = state.apply_core_event(CoreEvent::ArenaDelta {
            session_id,
            column_index: 0,
            text_delta: "Anthropic delta".into(),
            reasoning_delta: None,
        });
        let _ = state.apply_core_event(CoreEvent::ArenaDelta {
            session_id,
            column_index: 1,
            text_delta: "OpenAI delta".into(),
            reasoning_delta: None,
        });
        let _ = state.apply_core_event(CoreEvent::ArenaDelta {
            session_id,
            column_index: 2,
            text_delta: "Google delta".into(),
            reasoning_delta: None,
        });
        for idx in 0..3 {
            let _ = state.apply_core_event(CoreEvent::ArenaColumnFinished {
                session_id,
                column_index: idx,
                status: MessageStatus::Complete,
                usage: None,
                latency: None,
                cost_usd: None,
            });
        }
        assert!(!state.is_arena_streaming());
        let sess = state.arena_session.as_ref().expect("completed session");
        assert_eq!(sess.columns[0].content, "Anthropic delta");
        assert_eq!(sess.columns[1].content, "OpenAI delta");
        assert_eq!(sess.columns[2].content, "Google delta");

        // Once completed, removing column 0 clears arena_session (so PickArenaWinner can never
        // fire with shifted indices against the old backend session) while preserving the
        // remaining 2 slots [OpenAI, Google] ready for the next Run.
        assert!(state.remove_arena_slot(0));
        assert!(
            state.arena_session.is_none(),
            "removing a column from a completed session must reset arena_session"
        );
        let remaining = state.resolved_arena_targets();
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].model_id, "gpt-4.1");
        assert_eq!(remaining[1].model_id, "gemini-2.5-pro");
    }

    #[test]
    fn first_pending_tool_call_and_active_gate_respect_branch_mode_and_overlays() {
        let mut state = ShaleUiState::default();
        assert_eq!(state.first_pending_tool_call(), None);
        assert!(!state.has_active_pending_approval());

        let conv = Conversation::new("Approval test");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);
        let root_user = Message::user(conv_id, None, "Run tools");
        let root_id = root_user.id;
        tree.insert_message(root_user).expect("insert root");

        let mut approved_tc = ToolCallRecord::pending("shell", "ls", json!({}));
        approved_tc.approval = shale_core::ToolApprovalState::Approved;
        let pending_tc1 = ToolCallRecord::pending("shell", "cat", json!({"path": "a.txt"}));
        let pending_tc1_id = pending_tc1.id;
        let pending_tc2 = ToolCallRecord::pending("shell", "cat", json!({"path": "b.txt"}));
        let mut branch_a = Message::assistant(
            conv_id,
            Some(root_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Branch A",
            MessageStatus::Complete,
        );
        let branch_a_id = branch_a.id;
        branch_a.tool_calls = vec![approved_tc, pending_tc1, pending_tc2];
        tree.insert_message(branch_a).expect("insert branch A");

        // Second sibling branch with NO pending tool calls becomes active upon insert.
        let branch_b = Message::assistant(
            conv_id,
            Some(root_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Branch B",
            MessageStatus::Complete,
        );
        tree.insert_message(branch_b).expect("insert branch B");
        state.active_tree = Some(tree);

        // Inactive branch's pending calls must NOT be reported.
        assert_eq!(state.first_pending_tool_call(), None);
        assert!(!state.has_active_pending_approval());

        // Switch back to Branch A: first pending call (skipping approved) is reported.
        state
            .active_tree
            .as_mut()
            .expect("tree")
            .switch_to_branch(branch_a_id)
            .expect("switch to branch A");
        assert_eq!(
            state.first_pending_tool_call(),
            Some((conv_id, branch_a_id, pending_tc1_id))
        );
        assert!(state.has_active_pending_approval());

        // Non-Chat modes disable the active pending approval shortcut context.
        for mode in [AppMode::Arena, AppMode::Settings] {
            state.mode = mode;
            assert!(!state.has_active_pending_approval());
        }
        state.mode = AppMode::Chat;
        assert!(state.has_active_pending_approval());

        // Modal overlays and standalone/overlay Quick Ask also disable it.
        state.quick_ask_open = true;
        assert!(!state.has_active_pending_approval());
        state.quick_ask_open = false;

        state.model_picker_target = Some(ModelPickerTarget::ActiveChat);
        assert!(!state.has_active_pending_approval());
        state.model_picker_target = None;

        state.command_palette_open = true;
        assert!(!state.has_active_pending_approval());
        state.command_palette_open = false;

        state.global_search_open = true;
        assert!(!state.has_active_pending_approval());
        state.global_search_open = false;

        state.keyboard_cheatsheet_open = true;
        assert!(!state.has_active_pending_approval());
        state.keyboard_cheatsheet_open = false;

        state.standalone_quick_ask = true;
        assert!(!state.has_active_pending_approval());
        state.standalone_quick_ask = false;
        assert!(state.has_active_pending_approval());
    }

    #[test]
    fn generating_branch_points_at_row_where_branches_split() {
        let conv = Conversation::new("Split");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);
        let assistant = |parent, text: &str| {
            Message::assistant(
                conv_id,
                Some(parent),
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                text,
                MessageStatus::Complete,
            )
        };
        let mut insert = |msg| tree.insert_message(msg).expect("insert");
        let prompt_id = insert(Message::user(conv_id, None, "Prompt"));
        let viewed_id = insert(assistant(prompt_id, "Viewed"));
        let other_id = insert(assistant(prompt_id, "Other"));
        let follow_up_id = insert(Message::user(conv_id, Some(other_id), "Follow-up"));
        let live_id = insert(assistant(follow_up_id, ""));
        let other_root_id = insert(Message::user(conv_id, None, "Edited prompt"));
        tree.switch_to_branch(viewed_id).expect("view first reply");

        let mut state = ShaleUiState::default();
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });
        assert!(state.generating_branch().is_none());
        assert!(!state.is_streaming());
        let rebuilds = state.active_path_cache_rebuilds();

        // The first delta of an off-path reply is tracked without rebuilding the cache.
        state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: live_id,
            text_delta: "Hi".into(),
            reasoning_delta: None,
        });
        let generating = |state: &ShaleUiState| state.generating_branch().map(|(r, m)| (r, m.id));
        assert_eq!(generating(&state), Some((1, live_id)));
        assert_eq!(state.streaming_message_id(), Some(live_id));
        assert_eq!(state.active_path_cache_rebuilds(), rebuilds);

        // From another root, the branches split at the first row.
        let view = |state: &mut ShaleUiState, id| {
            let tree = state.active_tree.as_mut().expect("tree");
            tree.switch_to_branch(id).expect("switch");
        };
        view(&mut state, other_root_id);
        assert_eq!(generating(&state), Some((0, live_id)));

        // Viewing the streaming branch itself leaves nothing to point at.
        view(&mut state, live_id);
        assert_eq!(generating(&state), None);
        assert!(state.is_streaming());

        view(&mut state, viewed_id);
        state.apply_core_event(CoreEvent::StreamFinished {
            conversation_id: conv_id,
            message_id: live_id,
            usage: None,
            latency: None,
            pricing: None,
            status: MessageStatus::Complete,
        });
        assert_eq!(generating(&state), None);
        assert!(!state.is_streaming());
    }

    #[test]
    fn active_path_cache_precomputes_siblings_and_invalidates_on_updates() {
        let mut state = ShaleUiState::default();
        let conv = Conversation::new("Branching cache test");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);

        let u1_id = tree
            .insert_message(Message::user(conv_id, None, "Prompt 1"))
            .expect("insert u1");
        let a1_id = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(u1_id),
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                "Answer v1",
                MessageStatus::Complete,
            ))
            .expect("insert a1");
        let a2_id = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(u1_id),
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                "Answer v2",
                MessageStatus::Complete,
            ))
            .expect("insert a2");
        let a3_id = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(u1_id),
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                "Answer v3",
                MessageStatus::Complete,
            ))
            .expect("insert a3");
        tree.switch_to_branch(a2_id).expect("select middle sibling");

        let effect = state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });
        assert_eq!(effect.reset_scroller, Some(2));
        let rebuilds_after_load = state.active_path_cache_rebuilds();
        assert_eq!(rebuilds_after_load, 1);

        // Repeated reads must hit the cache with zero additional rebuilds.
        assert_eq!(state.active_message_count(), 2);
        assert_eq!(state.first_branched_row(), Some(1));
        assert_eq!(state.active_row_index(u1_id), Some(0));
        assert_eq!(state.active_row_index(a2_id), Some(1));
        assert_eq!(state.active_row_index(a1_id), None);
        assert_eq!(
            state.active_path_node(0),
            Some(ActivePathNode {
                message_id: u1_id,
                sibling_index: 0,
                sibling_count: 1,
                prev_sibling_id: None,
                next_sibling_id: None,
            })
        );
        assert_eq!(
            state.active_path_node(1),
            Some(ActivePathNode {
                message_id: a2_id,
                sibling_index: 1,
                sibling_count: 3,
                prev_sibling_id: Some(a1_id),
                next_sibling_id: Some(a3_id),
            })
        );
        assert_eq!(state.first_pending_tool_call(), None);
        assert!(!state.is_streaming());
        assert_eq!(state.streaming_message_id(), None);
        assert_eq!(state.active_path_cache_rebuilds(), rebuilds_after_load);

        // StreamDelta / StreamFinished update message content in place without rebuilding the path cache.
        let delta_eff = state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: a2_id,
            text_delta: " + more".into(),
            reasoning_delta: None,
        });
        assert_eq!(delta_eff.remeasure_row, Some(1));
        assert!(state.is_streaming());
        assert_eq!(state.streaming_message_id(), Some(a2_id));
        assert_eq!(state.active_path_cache_rebuilds(), rebuilds_after_load);

        let fin_eff = state.apply_core_event(CoreEvent::StreamFinished {
            conversation_id: conv_id,
            message_id: a2_id,
            usage: None,
            latency: None,
            pricing: None,
            status: MessageStatus::Complete,
        });
        assert_eq!(fin_eff.remeasure_row, Some(1));
        assert!(!state.is_streaming());
        assert_eq!(state.active_path_cache_rebuilds(), rebuilds_after_load);

        // ToolApprovalRequested invalidates the cache so first_pending_tool_call updates accurately.
        let tc = ToolCallRecord::pending("fs", "read_file", json!({"path": "README.md"}));
        let tc_id = tc.id;
        let approval_eff = state.apply_core_event(CoreEvent::ToolApprovalRequested {
            conversation_id: conv_id,
            message_id: a2_id,
            tool_call: tc.clone(),
        });
        assert_eq!(approval_eff.remeasure_row, Some(1));
        assert_eq!(
            state.first_pending_tool_call(),
            Some((conv_id, a2_id, tc_id))
        );
        assert_eq!(state.first_pending_tool_call_id(), Some(tc_id));

        let mut approved_tc = tc;
        approved_tc.approval = shale_core::ToolApprovalState::Approved;
        state.apply_core_event(CoreEvent::ToolCallUpdated {
            conversation_id: conv_id,
            message_id: a2_id,
            tool_call: approved_tc,
        });
        assert_eq!(state.first_pending_tool_call(), None);

        // MessageAdded rebuilds the cache with the new active leaf.
        let u2 = Message::user(conv_id, Some(a2_id), "Follow-up");
        let u2_id = u2.id;
        let add_eff = state.apply_core_event(CoreEvent::MessageAdded {
            conversation_id: conv_id,
            message: Box::new(u2),
        });
        assert_eq!(add_eff.reset_scroller, Some(3));
        assert_eq!(state.active_message_count(), 3);
        assert_eq!(state.active_row_index(u2_id), Some(2));

        // Direct tree branch switch is detected automatically on next read.
        let rebuilds_before_switch = state.active_path_cache_rebuilds();
        state
            .active_tree
            .as_mut()
            .expect("active_tree")
            .switch_to_branch(a1_id)
            .expect("switch to a1");
        assert_eq!(state.active_message_count(), 2);
        assert_eq!(
            state.active_path_node(1),
            Some(ActivePathNode {
                message_id: a1_id,
                sibling_index: 0,
                sibling_count: 3,
                prev_sibling_id: None,
                next_sibling_id: Some(a2_id),
            })
        );
        assert_eq!(
            state.active_path_cache_rebuilds(),
            rebuilds_before_switch + 1
        );

        // ConversationDeleted clears the tree and invalidates the cache.
        let del_eff = state.apply_core_event(CoreEvent::ConversationDeleted {
            conversation_id: conv_id,
        });
        assert_eq!(del_eff.reset_scroller, Some(0));
        assert_eq!(state.active_message_count(), 0);
        assert_eq!(state.first_branched_row(), None);
    }

    #[test]
    fn conversation_summary_updated_upserts_and_preserves_sidebar_sort_order() {
        let mut state = ShaleUiState::default();
        let now = Utc::now();

        let id_old = ConversationId::new();
        let id_mid = ConversationId::new();
        let id_new = ConversationId::new();

        // Insert out of order via incremental ConversationSummaryUpdated events.
        state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
            summary: ConversationSummary {
                id: id_old,
                title: "Older".into(),
                folder_id: None,
                pinned: false,
                preset_id: None,
                created_at: now - Duration::minutes(30),
                updated_at: now - Duration::minutes(30),
                message_count: 1,
                preview: Some("old preview".into()),
            },
        });
        state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
            summary: ConversationSummary {
                id: id_new,
                title: "Newest".into(),
                folder_id: None,
                pinned: false,
                preset_id: None,
                created_at: now - Duration::minutes(5),
                updated_at: now - Duration::minutes(5),
                message_count: 2,
                preview: Some("new preview".into()),
            },
        });
        state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
            summary: ConversationSummary {
                id: id_mid,
                title: "Middle".into(),
                folder_id: None,
                pinned: false,
                preset_id: None,
                created_at: now - Duration::minutes(15),
                updated_at: now - Duration::minutes(15),
                message_count: 3,
                preview: Some("mid preview".into()),
            },
        });

        let ids: Vec<ConversationId> = state.conversations.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![id_new, id_mid, id_old]);

        // Pinning the oldest conversation moves it to index 0 and updates preview/count.
        state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
            summary: ConversationSummary {
                id: id_old,
                title: "Older (Pinned)".into(),
                folder_id: None,
                pinned: true,
                preset_id: None,
                created_at: now - Duration::minutes(30),
                updated_at: now - Duration::minutes(30),
                message_count: 4,
                preview: Some("updated pinned preview".into()),
            },
        });
        assert_eq!(state.conversations.len(), 3);
        assert_eq!(state.conversations[0].id, id_old);
        assert_eq!(state.conversations[0].title, "Older (Pinned)");
        assert_eq!(state.conversations[0].message_count, 4);
        assert_eq!(
            state.conversations[0].preview.as_deref(),
            Some("updated pinned preview")
        );

        // ConversationDeleted removes it cleanly without needing ConversationsLoaded.
        state.apply_core_event(CoreEvent::ConversationDeleted {
            conversation_id: id_mid,
        });
        let remaining: Vec<ConversationId> = state.conversations.iter().map(|c| c.id).collect();
        assert_eq!(remaining, vec![id_old, id_new]);
    }

    #[test]
    fn arena_text_cache_reuses_arc_buffers_across_reads_and_single_column_deltas() {
        let mut state = ShaleUiState::loaded();
        let cols = vec![
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
            ArenaColumn::new(
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                ModelParams::default(),
            ),
            ArenaColumn::new(
                ProviderKind::Google,
                "gemini-2.5-pro",
                ModelParams::default(),
            ),
            ArenaColumn::new(ProviderKind::Ollama, "llama3.3", ModelParams::default()),
        ];
        let session = ArenaSession::new("Compare sorting algorithms", cols).expect("valid arena");
        let session_id = session.id;
        state.apply_core_event(CoreEvent::ArenaStarted {
            window_id: state.window_id,
            session: Box::new(session),
        });

        let prompt_a = state.arena_prompt_shared().expect("prompt cached");
        let col_a: Vec<Arc<str>> = (0..4)
            .map(|i| state.arena_column_content_shared(i).expect("col cached"))
            .collect();
        let model_a: Vec<Arc<str>> = (0..4)
            .map(|i| state.arena_column_model_id_shared(i).expect("model cached"))
            .collect();

        assert_eq!(state.arena_prompt_cache_allocations(), 1);
        assert_eq!(state.arena_content_cache_allocations(), 4);

        // Second read with no mutations reuses exact same Arc<str> allocations.
        let prompt_b = state.arena_prompt_shared().expect("prompt reused");
        assert!(Arc::ptr_eq(&prompt_a, &prompt_b));
        for (i, prev) in col_a.iter().enumerate() {
            let next = state.arena_column_content_shared(i).expect("col reused");
            assert!(Arc::ptr_eq(prev, &next), "column {i} must reuse Arc<str>");
        }
        assert_eq!(state.arena_prompt_cache_allocations(), 1);
        assert_eq!(state.arena_content_cache_allocations(), 4);

        // Delta on column 1 only allocates a new buffer for column 1; columns 0, 2, 3 & prompt reuse Arcs.
        state.apply_core_event(CoreEvent::ArenaDelta {
            session_id,
            column_index: 1,
            text_delta: "Merge sort is O(n log n).".into(),
            reasoning_delta: None,
        });

        let prompt_c = state.arena_prompt_shared().expect("prompt still reused");
        assert!(Arc::ptr_eq(&prompt_a, &prompt_c));
        assert_eq!(state.arena_prompt_cache_allocations(), 1);

        let col1_updated = state.arena_column_content_shared(1).expect("col 1 updated");
        assert_eq!(col1_updated.as_ref(), "Merge sort is O(n log n).");
        assert!(!Arc::ptr_eq(&col_a[1], &col1_updated));
        assert_eq!(state.arena_content_cache_allocations(), 5);

        for i in [0, 2, 3] {
            let unchanged = state
                .arena_column_content_shared(i)
                .expect("unchanged col reused");
            assert!(
                Arc::ptr_eq(&col_a[i], &unchanged),
                "unrelated column {i} must not reallocate on column 1 delta"
            );
        }
        assert_eq!(state.arena_content_cache_allocations(), 5);

        // Reasoning-only delta (empty text_delta) must not reallocate column content.
        state.apply_core_event(CoreEvent::ArenaDelta {
            session_id,
            column_index: 1,
            text_delta: String::new(),
            reasoning_delta: Some("thinking...".into()),
        });
        let col1_same = state
            .arena_column_content_shared(1)
            .expect("col 1 unchanged");
        assert!(Arc::ptr_eq(&col1_updated, &col1_same));
        assert_eq!(state.arena_content_cache_allocations(), 5);

        // Finishing columns & picking winner must not reallocate any column text.
        for i in 0..4 {
            state.apply_core_event(CoreEvent::ArenaColumnFinished {
                session_id,
                column_index: i,
                usage: None,
                latency: None,
                cost_usd: None,
                status: MessageStatus::Complete,
            });
        }
        state.apply_core_event(CoreEvent::ArenaWinnerPicked {
            session_id,
            column_index: 1,
        });
        assert!(Arc::ptr_eq(
            &col1_updated,
            &state.arena_column_content_shared(1).expect("col 1")
        ));
        assert_eq!(state.arena_content_cache_allocations(), 5);

        // Changing column 2 model refreshes only column 2's cached model_id.
        assert!(state.set_arena_slot_model(2, None, ProviderKind::OpenAi, "o3-mini"));
        assert_eq!(
            state
                .arena_column_model_id_shared(2)
                .expect("updated model")
                .as_ref(),
            "o3-mini"
        );
        assert!(Arc::ptr_eq(
            &model_a[0],
            &state.arena_column_model_id_shared(0).expect("col 0 model")
        ));

        // Starting a new ArenaSession resets the cache cleanly.
        let next_session = ArenaSession::new(
            "Second prompt",
            vec![
                ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
                ArenaColumn::new(
                    ProviderKind::Google,
                    "gemini-2.5-pro",
                    ModelParams::default(),
                ),
            ],
        )
        .expect("valid second arena");
        state.apply_core_event(CoreEvent::ArenaStarted {
            window_id: state.window_id,
            session: Box::new(next_session),
        });
        assert_eq!(
            state.arena_prompt_shared().expect("new prompt").as_ref(),
            "Second prompt"
        );
        assert_eq!(state.arena_prompt_cache_allocations(), 2);
    }

    #[test]
    fn sidebar_cache_memoizes_grouping_across_stream_deltas_and_invalidates_on_updates() {
        let mut state = ShaleUiState::default();
        let now = Utc::now();
        // Noon in the state's time zone, so the ages below fall on the same days at any hour.
        let seconds_to_noon = 12 * 3600
            - now
                .time()
                .signed_duration_since(NaiveTime::MIN)
                .num_seconds();
        state.timestamp_offset = FixedOffset::east_opt(seconds_to_noon as i32);
        let folder = Folder::new("Projects", 0);
        let folder_id = folder.id;

        let mut convs = Vec::with_capacity(500);
        for i in 0..500usize {
            let (pinned, fid, updated_at) = match i {
                0 => (true, None, now - Duration::minutes(1)),
                1 => (false, Some(folder_id), now - Duration::minutes(2)),
                2 => (false, None, now - Duration::hours(30)),
                3 => (false, None, now - Duration::days(5)),
                _ => (false, None, now - Duration::minutes(10 + i as i64)),
            };
            convs.push(ConversationSummary {
                id: ConversationId::new(),
                title: format!("Conversation {i:04}"),
                folder_id: fid,
                pinned,
                preset_id: None,
                created_at: updated_at,
                updated_at,
                message_count: 2,
                preview: None,
            });
        }

        let active_conv = Conversation::new("Active");
        let active_conv_id = active_conv.id;
        let mut tree = ConversationTree::new(active_conv);
        let u1 = Message::user(active_conv_id, None, "Hello");
        let u1_id = u1.id;
        tree.insert_message(u1).expect("insert user");
        let a1 = Message::assistant(
            active_conv_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            DEFAULT_MODEL_ID,
            "",
            MessageStatus::Streaming,
        );
        let a1_id = a1.id;
        tree.insert_message(a1).expect("insert assistant");

        state.apply_core_event(CoreEvent::ConversationsLoaded {
            conversations: convs,
            folders: vec![folder],
        });
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });

        let rows = state.sidebar_display_rows();
        let rebuilds_after_load = state.sidebar_cache_rebuilds();
        assert_eq!(rebuilds_after_load, 1);
        assert!(
            rows.iter()
                .any(|r| matches!(r, SidebarDisplayRow::SectionHeader(SidebarSection::Pinned)))
        );
        assert!(
            rows.iter()
                .any(|r| matches!(r, SidebarDisplayRow::FoldersHeader))
        );
        assert!(
            rows.iter()
                .any(|r| matches!(r, SidebarDisplayRow::SectionHeader(SidebarSection::Today)))
        );
        assert!(rows.iter().any(|r| matches!(
            r,
            SidebarDisplayRow::SectionHeader(SidebarSection::Yesterday)
        )));
        assert!(rows.iter().any(|r| matches!(
            r,
            SidebarDisplayRow::SectionHeader(SidebarSection::Previous7Days)
        )));
        assert_eq!(state.visible_sidebar_conversation_ids().len(), 500);
        assert_eq!(state.sidebar_cache_rebuilds(), rebuilds_after_load);

        // 50 streaming token deltas must never rebuild the grouped sidebar cache.
        for i in 0..50 {
            state.apply_core_event(CoreEvent::StreamDelta {
                conversation_id: active_conv_id,
                message_id: a1_id,
                text_delta: format!("tok{i} "),
                reasoning_delta: None,
            });
            let _ = state.sidebar_display_rows();
            let _ = state.visible_sidebar_conversation_ids();
        }
        assert_eq!(
            state.sidebar_cache_rebuilds(),
            rebuilds_after_load,
            "StreamDelta must not recompute grouped sidebar rows"
        );

        // Collapsing a folder invalidates the cache and hides foldered threads.
        state.collapsed_folders.insert(folder_id);
        state.bump_sidebar_generation();
        assert_eq!(state.visible_sidebar_conversation_ids().len(), 499);
        assert_eq!(state.sidebar_cache_rebuilds(), rebuilds_after_load + 1);

        // Filtering via sidebar_search_query rebuilds once and narrows results.
        state.sidebar_search_query = "0499".into();
        state.bump_sidebar_generation();
        let filtered = state.visible_sidebar_conversation_ids();
        assert_eq!(filtered.len(), 1);
        assert_eq!(state.sidebar_cache_rebuilds(), rebuilds_after_load + 2);
    }

    #[test]
    fn branch_map_cache_and_usage_skip_rebuilds_on_stream_deltas() {
        let mut state = ShaleUiState::default();
        let conv = Conversation::new("Branched");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);

        let u1 = Message::user(conv_id, None, "Compare schedulers");
        let u1_id = u1.id;
        tree.insert_message(u1).expect("insert user");

        let a1 = Message::assistant(
            conv_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            DEFAULT_MODEL_ID,
            "First branch",
            MessageStatus::Complete,
        );
        tree.insert_message(a1).expect("insert branch 1");

        let a2 = Message::assistant(
            conv_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            DEFAULT_MODEL_ID,
            "",
            MessageStatus::Streaming,
        );
        let a2_id = a2.id;
        tree.insert_message(a2).expect("insert branch 2");

        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });

        let (nodes, forks) = state.cached_branch_map();
        assert_eq!(nodes.len(), 3);
        assert_eq!(forks, 1);
        let branch_rebuilds = state.branch_map_cache_rebuilds();
        let path_rebuilds = state.active_path_cache_rebuilds();
        assert_eq!(branch_rebuilds, 1);

        // 50 streaming deltas must NOT rebuild branch map or active path caches.
        for i in 0..50 {
            state.apply_core_event(CoreEvent::StreamDelta {
                conversation_id: conv_id,
                message_id: a2_id,
                text_delta: format!("word{i} "),
                reasoning_delta: None,
            });
            let _ = state.cached_branch_map();
            let _ = state.active_path_usage_and_cost();
        }
        assert_eq!(
            state.branch_map_cache_rebuilds(),
            branch_rebuilds,
            "StreamDelta must not recompute inspector branch map"
        );
        assert_eq!(
            state.active_path_cache_rebuilds(),
            path_rebuilds,
            "StreamDelta must not rebuild active path cache"
        );

        // StreamFinished updates cached usage/cost and refreshes branch map once.
        state.apply_core_event(CoreEvent::StreamFinished {
            conversation_id: conv_id,
            message_id: a2_id,
            usage: Some(TokenUsage {
                input_tokens: 1_000,
                output_tokens: 250,
                cached_tokens: 200,
                reasoning_tokens: 0,
                ..TokenUsage::default()
            }),
            latency: None,
            pricing: None,
            status: MessageStatus::Complete,
        });
        let (usage, cost) = state.active_path_usage_and_cost();
        assert_eq!(usage.input_tokens, 1_000);
        assert_eq!(usage.output_tokens, 250);
        assert!(cost > 0.0);

        let (nodes_after, forks_after) = state.cached_branch_map();
        assert_eq!(nodes_after.len(), 3);
        assert_eq!(forks_after, 1);
        assert_eq!(state.branch_map_cache_rebuilds(), branch_rebuilds + 1);
        assert!(
            nodes_after
                .iter()
                .any(|row| row.message_id == a2_id && row.is_active_leaf)
        );
        let finished = state
            .active_tree
            .as_ref()
            .and_then(|tree| tree.get(a2_id))
            .expect("finished message");
        assert!(finished.preview_line(64).starts_with("word0"));
    }

    #[test]
    fn message_added_on_an_inactive_branch_keeps_the_open_branch_and_scroll_position() {
        let mut state = ShaleUiState::default();
        let mut tree = ConversationTree::new(Conversation::new("Compacted elsewhere"));
        let conv_id = tree.conversation().id;
        let prompt = Message::user(conv_id, None, "Prompt");
        let follow_up = Message::user(conv_id, Some(prompt.id), "Follow-up");
        let open_leaf = follow_up.id;
        tree.insert_message(prompt).expect("insert prompt");
        tree.insert_message(follow_up).expect("insert follow-up");
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree.clone()),
        });

        let summary = Message::system(conv_id, None, "Summary");
        let summary_id = summary.id;
        let effect = state.apply_core_event(CoreEvent::InactiveMessageAdded {
            conversation_id: conv_id,
            message: Box::new(summary.clone()),
        });
        assert_eq!(effect.reset_scroller, None);
        assert!(!effect.scroll_to_end);
        assert_eq!(effect.remeasure_row, Some(0));

        // The engine follows up with the conversation, which still has the same branch open.
        tree.insert_message(summary).expect("insert summary");
        tree.conversation_mut().active_leaf = Some(open_leaf);
        let effect = state.apply_core_event(CoreEvent::ConversationUpdated {
            conversation: tree.conversation().clone(),
        });
        assert_eq!(effect.reset_scroller, None);
        assert!(!effect.scroll_to_end);

        assert_eq!(state.active_message_count(), 2);
        assert_eq!(state.active_row_index(open_leaf), Some(1));
        assert_eq!(state.active_path_node(0).map(|n| n.sibling_count), Some(2));
        let tree = state.active_tree.as_ref().expect("active tree");
        assert!(tree.get(summary_id).is_some());
    }

    #[test]
    fn quick_ask_triggered_core_event_sets_open_quick_ask_effect() {
        let mut state = ShaleUiState::default();
        assert!(!state.quick_ask_open);

        let effect = state.apply_core_event(CoreEvent::QuickAskTriggered);
        assert!(effect.open_quick_ask);
        assert!(effect.reset_scroller.is_none());
        assert!(!effect.scroll_to_end);
    }

    #[test]
    fn global_shortcut_validator_detects_conflicts_and_reserved_keys() {
        assert_eq!(
            validate_global_shortcut_input("Alt+Space"),
            Ok("Alt+Space".to_owned())
        );
        assert_eq!(
            validate_global_shortcut_input("CmdOrCtrl+Shift+Space"),
            Ok("CmdOrCtrl+Shift+Space".to_owned())
        );
        // Ctrl+Alt is AltGr on Windows.
        if cfg!(target_os = "windows") {
            let alt_gr_err = validate_global_shortcut_input("ctrl-alt-q").unwrap_err();
            assert!(alt_gr_err.contains("AltGr"));
        } else {
            assert_eq!(
                validate_global_shortcut_input("ctrl-alt-q"),
                Ok("Ctrl+Alt+Q".to_owned())
            );
        }

        // Missing modifier rejected.
        assert!(validate_global_shortcut_input("Space").is_err());
        assert!(validate_global_shortcut_input("Shift+A").is_err());

        // OS-reserved shortcuts rejected. The table for all platforms is in shale-core.
        let reserved: &[&str] = if cfg!(target_os = "macos") {
            &["CmdOrCtrl+Space", "Ctrl+Space", "Cmd+W", "Cmd+Shift+4"]
        } else {
            &["Ctrl+Alt+Delete", "Alt+F4", "Super+L"]
        };
        for raw in reserved {
            let err = validate_global_shortcut_input(raw).unwrap_err();
            assert!(err.contains("reserved"), "{raw}: {err}");
        }
        if cfg!(target_os = "macos") {
            assert_eq!(
                validate_global_shortcut_input("Cmd+L"),
                Ok("Super+L".to_owned())
            );
        }

        // Built-in Shale shortcuts rejected with specific conflict label.
        let palette_err = validate_global_shortcut_input("CmdOrCtrl+K").unwrap_err();
        assert!(palette_err.contains("Command Palette"));
        let arena_err = validate_global_shortcut_input("CmdOrCtrl+Shift+A").unwrap_err();
        assert!(arena_err.contains("Multi-Model Arena"));

        for (raw, label) in [
            ("CmdOrCtrl+Shift+N", "New Window"),
            ("CmdOrCtrl+U", "Attach File"),
            ("CmdOrCtrl+1", "Select Preset 1"),
            ("CmdOrCtrl+0", "Zoom Reset"),
            ("CmdOrCtrl+Shift+R", "Regenerate Conversation Title"),
        ] {
            let err = validate_global_shortcut_input(raw).unwrap_err();
            assert!(err.contains(&format!("'{label}'")), "{raw}: {err}");
        }

        // Multi-primary shortcuts (e.g. Ctrl+Super+K) must NOT falsely conflict with single-primary shortcuts.
        assert_eq!(
            validate_global_shortcut_input("Ctrl+Super+K"),
            Ok("Ctrl+Super+K".to_owned())
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(
            validate_global_shortcut_input("CmdOrCtrl+Super+K"),
            Ok("CmdOrCtrl+Super+K".to_owned())
        );
        #[cfg(target_os = "macos")]
        {
            // On macOS, CmdOrCtrl resolves to Super/Cmd, so CmdOrCtrl+Super+K collapses to ⌘K (Command Palette).
            let dup_cmd_err = validate_global_shortcut_input("CmdOrCtrl+Super+K").unwrap_err();
            assert!(dup_cmd_err.contains("Command Palette"));
            assert_eq!(
                validate_global_shortcut_input("CmdOrCtrl+Ctrl+K"),
                Ok("CmdOrCtrl+Ctrl+K".to_owned())
            );
        }

        // Bare function keys pass UI validation (matching backend parse_shortcut).
        assert_eq!(validate_global_shortcut_input("F8"), Ok("F8".to_owned()));
    }

    #[test]
    fn quick_ask_hints_name_the_shortcut_that_works() {
        let default = format_global_shortcut_display(DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT);
        let custom = format_global_shortcut_display("Ctrl+Super+K");
        let mut state = ShaleUiState::default();
        assert_eq!(state.quick_ask_shortcut_label(), default);
        assert_eq!(state.quick_ask_shortcut_rows().len(), 1);

        let mut preferences = state.to_preferences();
        preferences.global_quick_ask_shortcut = "Ctrl+Super+K".into();
        state.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
        assert_eq!(state.quick_ask_shortcut_label(), custom);
        assert_eq!(
            state.quick_ask_shortcut_rows(),
            [
                ("Quick Ask Spotlight", custom),
                ("Quick Ask (inside Shale)", default.clone()),
            ]
        );

        // A shortcut that is not allowed stays readable, but no hint offers it.
        let mut preferences = state.to_preferences();
        preferences.global_quick_ask_shortcut = "CmdOrCtrl+Shift+N".into();
        state.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
        assert_eq!(state.global_quick_ask_shortcut, "CmdOrCtrl+Shift+N");
        assert!(
            state
                .saved_shortcut_problem()
                .is_some_and(|problem| problem.contains("New Window"))
        );
        assert_eq!(state.quick_ask_shortcut_label(), default);

        // The portal may grant another shortcut, and saving preferences keeps it.
        let status = |state, shortcut: &str| CoreEvent::GlobalHotkeyStatusUpdated {
            status: GlobalHotkeyStatus {
                state,
                shortcut: shortcut.to_owned(),
                ..GlobalHotkeyStatus::default()
            },
        };
        state.apply_core_event(status(GlobalHotkeyState::Active, "Super+J"));
        let preferences = state.to_preferences();
        state.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
        assert_eq!(state.quick_ask_shortcut_label(), "Super+J");

        // Without a system-wide shortcut, only the one inside Shale works.
        state.apply_core_event(status(GlobalHotkeyState::Degraded, "Super+J"));
        assert_eq!(state.quick_ask_shortcut_label(), default);
    }

    #[test]
    fn knowledge_index_events_surface_semantic_coverage_and_failures() {
        let mut state = ShaleUiState::default();
        let summary = |semantic_chunk_count| shale_core::KnowledgeFolderSummary {
            id: "kb".into(),
            name: "docs".into(),
            root_path: "docs".into(),
            enabled: true,
            doc_count: 3,
            chunk_count: 3,
            semantic_chunk_count,
            last_indexed_at: None,
            index_report: None,
            index_state: KnowledgeIndexState::Ready,
            storage_bytes: None,
        };
        let indexed = |embedded, failed| CoreEvent::KnowledgeFolderIndexed {
            folder_id: "kb".into(),
            folder_name: Some("docs".into()),
            files_indexed: 3,
            chunks_indexed: 3,
            semantic_chunks_embedded: embedded,
            semantic_chunks_failed: failed,
            files_skipped: 0,
            files_removed: 0,
            doc_count: 3,
            chunk_count: 3,
            elapsed_ms: 5,
        };

        state.apply_core_event(indexed(2, 1));
        let toast = state.notifications.last().expect("toast");
        assert_eq!(toast.level, NotificationLevel::Warning);
        assert!(toast.message.contains("2 embedded, 1 failed"));

        state.apply_core_event(indexed(0, 0));
        let toast = state.notifications.last().expect("toast");
        assert_eq!(toast.level, NotificationLevel::Success);
        assert!(!toast.message.contains("semantic"));

        state.apply_core_event(CoreEvent::KnowledgeFoldersUpdated {
            folders: vec![summary(Some(2))],
        });
        assert_eq!(
            state.knowledge_folders[0].stats_label(),
            "3 files · 3 chunks · 2/3 semantic"
        );
        state.apply_core_event(CoreEvent::KnowledgeFoldersUpdated {
            folders: vec![summary(None)],
        });
        assert_eq!(
            state.knowledge_folders[0].stats_label(),
            "3 files · 3 chunks"
        );
    }

    #[test]
    fn global_hotkey_status_event_and_preferences_roundtrip() {
        let mut state = ShaleUiState::default();
        assert_eq!(
            state.global_quick_ask_shortcut,
            DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT
        );
        assert!(!state.keep_in_tray);

        state.apply_core_event(CoreEvent::GlobalHotkeyStatusUpdated {
            status: GlobalHotkeyStatus {
                state: GlobalHotkeyState::Degraded,
                backend: "Wayland XDG GlobalShortcuts Portal".into(),
                shortcut: "Ctrl+Shift+Space".into(),
                portal_trigger_description: None,
                diagnostic: Some("portal unavailable".into()),
                fallback_instructions: Some("Install xdg-desktop-portal-hyprland".into()),
            },
        });
        assert_eq!(
            state.global_hotkey_status.state,
            GlobalHotkeyState::Degraded
        );
        assert!(state.global_shortcut_conflict.is_none());

        state.global_quick_ask_shortcut = "Alt+Space".into();
        state.keep_in_tray = true;
        state.show_timestamps = false;
        let prefs = state.to_preferences();
        assert_eq!(prefs.global_quick_ask_shortcut, "Alt+Space");
        assert!(prefs.keep_in_tray);
        assert!(!prefs.show_timestamps);

        let mut restored = ShaleUiState::default();
        restored.apply_core_event(CoreEvent::PreferencesLoaded { preferences: prefs });
        assert_eq!(restored.global_quick_ask_shortcut, "Alt+Space");
        assert!(restored.keep_in_tray);
        assert!(!restored.show_timestamps);
    }

    #[test]
    fn unconfirmed_preference_change_survives_loads_until_its_value_comes_back() {
        let prompt = |text: &str| PreferenceChange::SystemPrompt(Some(text.into()));
        let loaded = |text: &str, compact_density: bool| {
            let mut preferences = AppPreferences {
                compact_density,
                ..AppPreferences::default()
            };
            prompt(text).apply_to(&mut preferences);
            CoreEvent::PreferencesLoaded { preferences }
        };
        let shown = |state: &ShaleUiState| state.model_params.system_prompt.clone().unwrap();

        let mut state = ShaleUiState::default();
        state.change_preference(prompt("Fre"));
        assert_eq!(state.take_unsent_preference_changes(), [prompt("Fre")]);
        assert!(state.take_unsent_preference_changes().is_empty());
        state.change_preference(prompt("French"));

        // Another window changes something else, then the first save comes back late.
        state.apply_core_event(loaded("old", true));
        assert_eq!(shown(&state), "French");
        assert!(state.compact_density);
        state.apply_core_event(loaded("Fre", true));
        assert_eq!(shown(&state), "French");

        // Once this window's own save is back, a newer prompt from another window applies.
        assert_eq!(state.take_unsent_preference_changes(), [prompt("French")]);
        state.apply_core_event(loaded("French", true));
        state.apply_core_event(loaded("German", true));
        assert_eq!(shown(&state), "German");
    }

    #[test]
    fn change_that_could_not_be_saved_gives_way_to_a_newer_stored_value() {
        let prompt = |text: &str| PreferenceChange::SystemPrompt(Some(text.into()));
        let loaded = |text: &str, compact_density: bool| {
            let mut preferences = AppPreferences {
                compact_density,
                ..AppPreferences::default()
            };
            prompt(text).apply_to(&mut preferences);
            CoreEvent::PreferencesLoaded { preferences }
        };
        let saved_prompt = |state: &ShaleUiState| state.to_preferences().model_params.system_prompt;

        let mut state = ShaleUiState::default();
        state.apply_core_event(loaded("old", false));
        state.change_preference(prompt("French"));
        assert_eq!(state.take_unsent_preference_changes(), [prompt("French")]);
        state.apply_core_event(CoreEvent::PreferenceChangeFailed {
            change: prompt("French"),
        });

        // Another window changes something else: the stored prompt is still the old one.
        state.apply_core_event(loaded("old", true));
        assert_eq!(saved_prompt(&state).as_deref(), Some("French"));

        // Another window saves a newer prompt, which this window's next save must not undo.
        state.apply_core_event(loaded("German", true));
        assert_eq!(saved_prompt(&state).as_deref(), Some("German"));

        // Without a newer value, the refused change is sent again with the next one.
        let failed = CoreEvent::PreferenceChangeFailed {
            change: prompt("Greek"),
        };
        state.change_preference(prompt("Greek"));
        state.take_unsent_preference_changes();
        state.apply_core_event(failed);
        assert_eq!(state.take_unsent_preference_changes(), [prompt("Greek")]);

        // A late failure does not touch an edit made since.
        state.change_preference(prompt("Dutch"));
        assert_eq!(state.take_unsent_preference_changes(), [prompt("Dutch")]);
        state.apply_core_event(CoreEvent::PreferenceChangeFailed {
            change: prompt("French"),
        });
        assert!(state.take_unsent_preference_changes().is_empty());
    }

    #[test]
    fn applying_a_preset_drops_an_unsaved_prompt_edit() {
        let mut state = ShaleUiState::loaded();
        state.change_preference(PreferenceChange::SystemPrompt(Some("Draft".into())));
        let preset = state.presets[0].clone();
        state.apply_preset(&preset);
        assert!(state.take_unsent_preference_changes().is_empty());
    }

    fn window_state() -> ShaleUiState {
        ShaleUiState {
            multi_window_scoped: true,
            providers_loaded: true,
            ..ShaleUiState::default()
        }
    }

    fn two_column_session(prompt: &str) -> ArenaSession {
        let column = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default());
        ArenaSession::new(prompt, vec![column.clone(), column]).expect("valid session")
    }

    #[test]
    fn arena_run_of_another_window_changes_nothing_here() {
        let mut state = window_state();
        let own = two_column_session("window A prompt");
        state.apply_core_event(CoreEvent::ArenaStarted {
            window_id: state.window_id,
            session: Box::new(own.clone()),
        });
        assert_eq!(state.mode, AppMode::Arena);
        state.mode = AppMode::Chat;
        let slots = state.arena_slots.clone();

        let other = ArenaSession::new(
            "window B prompt",
            vec![ArenaColumn::new(
                ProviderKind::Google,
                "gemini-2.5-pro",
                ModelParams::default(),
            )],
        )
        .expect("valid session");
        state.apply_core_event(CoreEvent::ArenaStarted {
            window_id: WindowId::new(),
            session: Box::new(other),
        });
        assert_eq!(state.mode, AppMode::Chat);
        assert_eq!(state.arena_session.as_ref().map(|s| s.id), Some(own.id));
        assert_eq!(state.arena_slots, slots);
    }

    #[test]
    fn arena_history_ignores_replies_to_other_windows_and_unlocks_ended_runs() {
        let mut state = window_state();
        let session = two_column_session("Still running elsewhere");
        let id = session.id;
        let listed = |window_id, sessions| CoreEvent::ArenaSessionsListed {
            window_id,
            sessions,
            has_more: false,
        };
        state.apply_core_event(listed(
            state.window_id,
            vec![ArenaSessionSummary::new(&session, true)],
        ));

        // Another window lists fewer runs, or fails to.
        state.apply_core_event(listed(WindowId::new(), Vec::new()));
        state.apply_core_event(CoreEvent::ArenaSessionsListFailed {
            window_id: WindowId::new(),
        });
        assert!(!state.arena_history.load_failed);
        let running = |state: &ShaleUiState| {
            let sessions = state.arena_history.sessions.as_ref().expect("list kept");
            sessions[0].is_running
        };

        // One finished column does not end the run.
        state.apply_core_event(CoreEvent::ArenaColumnFinished {
            session_id: id,
            column_index: 0,
            usage: None,
            latency: None,
            cost_usd: None,
            status: MessageStatus::Complete,
        });
        assert!(running(&state));
        state.apply_core_event(CoreEvent::ArenaRunEnded { session_id: id });
        assert!(!running(&state));
    }

    #[test]
    fn window_keeps_its_model_parameters_and_preset() {
        let loaded = |model: &str, prompt: &str| {
            let mut preferences = AppPreferences {
                active_model_id: model.into(),
                active_provider: ProviderKind::OpenAi,
                ..AppPreferences::default()
            };
            preferences.model_params.system_prompt = Some(prompt.into());
            CoreEvent::PreferencesLoaded { preferences }
        };
        let presets = builtin_presets();
        let presets_loaded =
            |presets: &[AssistantPreset], active: usize| CoreEvent::PresetsUpdated {
                presets: presets.to_vec(),
                active_preset_id: Some(presets[active].id),
            };

        // A new window starts with the shared default.
        let mut a = window_state();
        let effect = a.apply_core_event(loaded("default-model", "Default"));
        assert!(effect.sync_model_params);
        a.apply_core_event(presets_loaded(&presets, 1));
        assert_eq!(a.active_model_id, "default-model");
        assert_eq!(a.active_preset_id, Some(presets[1].id));

        // Its own choice becomes the default for the next new window.
        a.select_model(ProviderKind::OpenAi, "window-a");
        assert_eq!(a.preferences_to_save().active_model_id, "window-a");

        // Another window chooses something else, or a third one opens and reloads everything.
        let effect = a.apply_core_event(loaded("window-b", "From B"));
        assert!(!effect.sync_model_params);
        a.apply_core_event(presets_loaded(&presets, 2));
        assert_eq!(a.active_model_id, "window-a");
        assert_eq!(a.model_params.system_prompt.as_deref(), Some("Default"));
        assert_eq!(a.active_preset_id, Some(presets[1].id));

        // Saving an unrelated setting here must not undo the choice made there.
        a.compact_density = true;
        let saved = a.preferences_to_save();
        assert!(saved.compact_density);
        assert_eq!(saved.active_model_id, "window-b");
        assert_eq!(saved.model_params.system_prompt.as_deref(), Some("From B"));
        // Choosing the same model again is still a choice.
        a.select_model(ProviderKind::OpenAi, "window-a");
        assert_eq!(a.preferences_to_save().active_model_id, "window-a");
        // Also before the save has come back.
        assert_eq!(a.preferences_to_save().active_model_id, "window-a");

        // A preset deleted elsewhere is gone here too.
        a.apply_core_event(presets_loaded(&presets[2..], 0));
        assert_eq!(a.active_preset_id, None);
    }

    #[test]
    fn commands_name_the_preset_only_once_the_stored_ones_are_known() {
        let mut state = window_state();
        assert!(state.active_preset_id.is_some(), "a built-in one is shown");
        assert_eq!(state.active_preset_for_command(), ActivePreset::Unknown);

        let presets = builtin_presets();
        let id = presets[1].id;
        for (active, expected) in [(Some(id), ActivePreset::Id(id)), (None, ActivePreset::None)] {
            let mut state = window_state();
            state.apply_core_event(CoreEvent::PresetsUpdated {
                presets: presets.clone(),
                active_preset_id: active,
            });
            assert_eq!(state.active_preset_for_command(), expected);
        }
        state.apply_preset(&presets[2]);
        assert_eq!(state.active_preset_for_command(), ActivePreset::Unknown);
    }

    #[test]
    fn changed_parameter_does_not_undo_the_model_chosen_in_another_window() {
        let loaded = |model: &str| CoreEvent::PreferencesLoaded {
            preferences: AppPreferences {
                active_model_id: model.into(),
                active_provider: ProviderKind::OpenAi,
                ..AppPreferences::default()
            },
        };
        let mut a = window_state();
        a.apply_core_event(loaded("default-model"));
        a.apply_core_event(loaded("window-b"));

        a.change_preference(PreferenceChange::Temperature(Some(0.3)));
        a.compact_density = true;
        let saved = a.preferences_to_save();
        assert_eq!(saved.active_model_id, "window-b");
        assert_eq!(saved.model_params.temperature, Some(0.3));
        assert_eq!(a.active_model_id, "default-model");
    }

    #[test]
    fn preset_edited_elsewhere_applies_here_without_becoming_a_choice() {
        let mut presets = builtin_presets();
        let updated = |presets: &[AssistantPreset], active: usize| CoreEvent::PresetsUpdated {
            presets: presets.to_vec(),
            active_preset_id: Some(presets[active].id),
        };
        let mut a = window_state();
        a.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: AppPreferences::default(),
        });
        a.apply_core_event(updated(&presets, 0));
        let preset = presets[0].clone();
        a.apply_preset(&preset);
        let _ = a.preferences_to_save();

        // Another window selects the second preset and edits the one that is active here.
        presets[0].system_prompt = "Edited elsewhere".into();
        a.apply_core_event(updated(&presets, 1));
        assert_eq!(a.active_preset_id, Some(presets[0].id));
        assert_eq!(
            a.model_params.system_prompt.as_deref(),
            Some("Edited elsewhere")
        );
        assert_eq!(a.saved_chat_settings, Some(a.chat_settings()));
    }

    #[test]
    fn stream_error_and_token_rate_belong_to_the_open_conversation() {
        let mut state = window_state();
        let open = Conversation::new("Open");
        let open_id = open.id;
        state.active_tree = Some(ConversationTree::new(open));
        let failed = |conversation_id| CoreEvent::StreamError {
            conversation_id,
            message_id: MessageId::new(),
            error: "429 rate limited".into(),
            usage: None,
        };
        let delta = |conversation_id| CoreEvent::StreamDelta {
            conversation_id,
            message_id: MessageId::new(),
            text_delta: "word".into(),
            reasoning_delta: None,
        };

        let samples = state.token_rate_samples.len();
        state.apply_core_event(delta(ConversationId::new()));
        state.apply_core_event(failed(ConversationId::new()));
        assert_eq!(state.token_rate_samples.len(), samples);
        // It names the other conversation and leads to it.
        assert_eq!(state.notifications.len(), 1);
        assert!(state.notifications[0].opens.is_some());
        state.notifications.clear();

        state.apply_core_event(delta(open_id));
        state.apply_core_event(failed(open_id));
        assert_eq!(state.token_rate_samples.len(), samples + 1);
        assert_eq!(state.notifications.len(), 1);
        assert_eq!(state.notifications[0].message, "429 rate limited");

        // Where the app picks the window, it also delivers the toast.
        state.notifications.clear();
        state.notices_shown_by_app = true;
        state.apply_core_event(failed(open_id));
        assert!(state.notifications.is_empty());
    }

    /// Chat with one finished exchange and a reply that is about to stream.
    fn chat_with_streaming_reply() -> (ShaleUiState, ConversationId, MessageId) {
        let conversation = Conversation::new("Find");
        let conversation_id = conversation.id;
        let mut tree = ConversationTree::new(conversation);
        let mut parent = None;
        for text in ["foo and foo", "Foo again"] {
            parent = Some(
                tree.insert_message(Message::user(conversation_id, parent, text))
                    .unwrap(),
            );
        }
        let mut state = window_state();
        state.active_tree = Some(tree);
        state.rebuild_active_path_cache();
        state.in_chat_find_open = true;
        state.in_chat_find_query = "foo".into();
        state.recompute_in_chat_find_matches();
        state.in_chat_find_current = 2;

        let reply = Message::assistant(
            conversation_id,
            parent,
            ProviderKind::OpenAi,
            "gpt-4.1",
            "",
            MessageStatus::Streaming,
        );
        let reply_id = reply.id;
        state.apply_core_event(CoreEvent::MessageAdded {
            conversation_id,
            message: Box::new(reply),
        });
        (state, conversation_id, reply_id)
    }

    #[test]
    fn find_in_chat_follows_a_streaming_reply_and_keeps_the_chosen_match() {
        let (mut state, conversation_id, reply_id) = chat_with_streaming_reply();
        let chosen = state.current_in_chat_find_match();
        assert_eq!(state.in_chat_find_matches.len(), 3);

        // Matches split between deltas, in either field, in text of any byte length.
        for (text, reasoning) in [
            ("", Some("thinking fo")),
            ("A f", Some("o, foofo")),
            ("oo é f\u{212a} fO", Some("o")),
            ("O. fooo", None),
            ("oo", None),
            ("foo", Some(" foo")),
        ] {
            state.apply_core_event(CoreEvent::StreamDelta {
                conversation_id,
                message_id: reply_id,
                text_delta: text.into(),
                reasoning_delta: reasoning.map(Into::into),
            });
            // Same result as searching the whole chat again.
            let mut searched_again = state.clone();
            searched_again.recompute_in_chat_find_matches();
            assert_eq!(
                state.in_chat_find_matches,
                searched_again.in_chat_find_matches
            );
            assert_eq!(
                state.in_chat_find_matches_by_message,
                searched_again.in_chat_find_matches_by_message
            );
            assert_eq!(
                state.in_chat_find_matched_rows,
                searched_again.in_chat_find_matched_rows
            );
            assert_eq!(state.current_in_chat_find_match(), chosen);
        }
        assert!(state.in_chat_find_matches.len() > 3);
        for field in [InChatFindField::Reasoning, InChatFindField::Content] {
            assert!(
                !state
                    .in_chat_find_matches_for_message(reply_id, field)
                    .is_empty()
            );
        }
    }

    #[test]
    fn find_in_chat_keeps_the_chosen_match_when_an_earlier_reply_grows() {
        let (mut state, conversation_id, reply_id) = chat_with_streaming_reply();
        let follow_up = Message::user(conversation_id, Some(reply_id), "foo last");
        let follow_up_id = follow_up.id;
        state.apply_core_event(CoreEvent::MessageAdded {
            conversation_id,
            message: Box::new(follow_up),
        });
        assert_eq!(state.in_chat_find_matches.len(), 4);
        state.in_chat_find_current = 3;

        state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id,
            message_id: reply_id,
            text_delta: "foo foo".into(),
            reasoning_delta: None,
        });
        assert_eq!(state.in_chat_find_current, 5);
        let chosen = state.current_in_chat_find_match().expect("chosen match");
        assert_eq!(chosen.message_id, follow_up_id);
        assert_eq!(
            state.in_chat_find_matches_for_message(follow_up_id, InChatFindField::Content),
            [(5, 0..3)]
        );
    }

    #[test]
    fn collapsing_the_inspector_for_the_artifact_pane_is_never_saved() {
        let mut state = ShaleUiState {
            inspector_collapsed: true,
            ..ShaleUiState::default()
        };
        state.artifact_pane.open = true;
        state.artifact_pane.set_width(650.0);
        state.artifact_pane.restore_inspector_on_close = true;

        let saved = state.to_preferences();
        assert!(!saved.inspector_collapsed);
        let mut relaunched = ShaleUiState::default();
        relaunched.apply_core_event(CoreEvent::PreferencesLoaded { preferences: saved });
        assert!(!relaunched.inspector_collapsed);
        assert!(relaunched.artifact_pane.open);
        assert_eq!(relaunched.artifact_pane.width_px, 650.0);

        // Showing and hiding it by hand meanwhile is the user's own choice.
        state.toggle_inspector_for_width(1_200.0);
        assert!(!state.to_preferences().inspector_collapsed);
        state.toggle_inspector_for_width(1_200.0);
        assert!(state.to_preferences().inspector_collapsed);
    }

    #[test]
    fn artifact_pane_state_resets_on_conversation_switch_delete_and_branch_switch() {
        let mut state = ShaleUiState::default();

        // Conversation A with two revisions of `app.rs` on branch 1 and a single-revision
        // sibling branch 2 (where `can_diff == false`).
        let conv_a = Conversation::new("Conv A");
        let conv_a_id = conv_a.id;
        let mut tree_a = ConversationTree::new(conv_a.clone());
        let u1_id = tree_a
            .insert_message(Message::user(conv_a_id, None, "write app.rs"))
            .unwrap();
        let a1_id = tree_a
            .insert_message(Message::assistant(
                conv_a_id,
                Some(u1_id),
                ProviderKind::Anthropic,
                "claude-sonnet-4-6",
                "```rust:app.rs\nfn main() {\n    println!(\"v1\");\n}\n```",
                MessageStatus::Complete,
            ))
            .unwrap();
        let a2_id = tree_a
            .insert_message(Message::assistant(
                conv_a_id,
                Some(a1_id),
                ProviderKind::Anthropic,
                "claude-sonnet-4-6",
                "```rust:app.rs\nfn main() {\n    println!(\"v2\");\n}\n```",
                MessageStatus::Complete,
            ))
            .unwrap();
        // Sibling branch off u1 with only a single plain-text code block (no diff, no preview).
        let a_alt_id = tree_a
            .insert_message(Message::assistant(
                conv_a_id,
                Some(u1_id),
                ProviderKind::Anthropic,
                "claude-sonnet-4-6",
                "```rust:other.rs\nfn alt() {}\n```",
                MessageStatus::Complete,
            ))
            .unwrap();
        tree_a.conversation_mut().active_leaf = Some(a2_id);

        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_a),
        });

        // Populate artifact pane with ad-hoc block, selection, hunk, and SplitDiff view mode.
        let ad_hoc =
            shale_core::ArtifactHistory::from_ad_hoc(a2_id, 0, Some("rust"), "let x = 1;", true);
        state.artifact_pane.open = true;
        state.artifact_pane.ad_hoc_artifact = Some(ad_hoc);
        state.artifact_pane.selected_artifact_id = Some("file:app.rs".to_owned());
        state.artifact_pane.selected_version_idx = 1;
        state.artifact_pane.view_mode = ArtifactViewMode::SplitDiff;
        state.artifact_pane.active_hunk_idx = 2;
        state.artifact_pane.select_line(3, false);

        // 1. Branch switch within Conv A to `a_alt` clears ad_hoc, line selection, hunk,
        // missing selected_artifact_id, and clamps SplitDiff -> Code since `other.rs` has only v1.
        let mut updated_conv_a = conv_a;
        updated_conv_a.active_leaf = Some(a_alt_id);
        state.apply_core_event(CoreEvent::ConversationUpdated {
            conversation: updated_conv_a,
        });
        assert!(state.artifact_pane.ad_hoc_artifact.is_none());
        assert!(state.artifact_pane.selected_artifact_id.is_none());
        assert_eq!(state.artifact_pane.selected_version_idx, 0);
        assert_eq!(state.artifact_pane.active_hunk_idx, 0);
        assert!(state.artifact_pane.selected_line_range().is_none());
        assert_eq!(state.artifact_pane.view_mode, ArtifactViewMode::Code);

        // 2. Switching to Conversation B clears ad_hoc_artifact and all selection state.
        state.artifact_pane.ad_hoc_artifact = Some(shale_core::ArtifactHistory::from_ad_hoc(
            a_alt_id,
            0,
            Some("python"),
            "print(1)",
            true,
        ));
        state.artifact_pane.selected_artifact_id = Some("file:other.rs".to_owned());
        state.artifact_pane.selected_version_idx = 3;
        state.artifact_pane.view_mode = ArtifactViewMode::Preview;
        state.artifact_pane.active_hunk_idx = 1;
        state.artifact_pane.select_line(1, false);

        let conv_b = Conversation::new("Conv B");
        let conv_b_id = conv_b.id;
        let tree_b = ConversationTree::new(conv_b);
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_b),
        });
        assert!(state.artifact_pane.ad_hoc_artifact.is_none());
        assert!(state.artifact_pane.selected_artifact_id.is_none());
        assert_eq!(state.artifact_pane.selected_version_idx, 0);
        assert_eq!(state.artifact_pane.active_hunk_idx, 0);
        assert!(state.artifact_pane.selected_line_range().is_none());
        assert_eq!(state.artifact_pane.view_mode, ArtifactViewMode::Code);

        // 3. Deleting the active conversation clears stale ad_hoc_artifact and selection state.
        state.artifact_pane.ad_hoc_artifact = Some(shale_core::ArtifactHistory::from_ad_hoc(
            a_alt_id,
            0,
            Some("python"),
            "print(2)",
            true,
        ));
        state.artifact_pane.selected_artifact_id = Some("stale".to_owned());
        state.artifact_pane.view_mode = ArtifactViewMode::UnifiedDiff;
        state.artifact_pane.select_line(2, false);

        state.apply_core_event(CoreEvent::ConversationDeleted {
            conversation_id: conv_b_id,
        });
        assert!(state.artifact_pane.ad_hoc_artifact.is_none());
        assert!(state.artifact_pane.selected_artifact_id.is_none());
        assert!(state.artifact_pane.selected_line_range().is_none());
        assert_eq!(state.artifact_pane.view_mode, ArtifactViewMode::Code);
    }

    #[test]
    fn opened_snippet_stays_open_when_its_reply_ends_and_it_joins_an_earlier_artifact() {
        let code: String = (0..15).map(|n| format!("value_{n} = {n}\n")).collect();
        let edited = code.replace("value_3 = 3", "value_3 = 33");
        let mut tree = ConversationTree::new(Conversation::new("Join"));
        let conversation_id = tree.conversation().id;
        let mut parent = None;
        for (content, status) in [
            (format!("```python\n{code}```"), MessageStatus::Complete),
            (format!("```py\n{edited}```"), MessageStatus::Streaming),
        ] {
            parent = Some(
                tree.insert_message(Message::assistant(
                    conversation_id,
                    parent,
                    ProviderKind::Anthropic,
                    "claude-sonnet-4-6",
                    content,
                    status,
                ))
                .unwrap(),
            );
        }
        let mut state = ShaleUiState::default();
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });
        let streaming = state.branch_artifacts();
        assert_eq!(streaming.len(), 2);
        state.artifact_pane.open = true;
        state.artifact_pane.selected_artifact_id = Some(streaming[1].id.clone());

        state.apply_core_event(CoreEvent::StreamFinished {
            conversation_id,
            message_id: parent.unwrap(),
            usage: None,
            latency: None,
            pricing: None,
            status: MessageStatus::Complete,
        });
        assert_eq!(state.branch_artifacts().len(), 1);
        let (history, revision) = state.active_artifact_revision().expect("still open");
        assert_eq!(history.version_count(), 2);
        assert_eq!(revision.version, 2);
        assert!(revision.content.contains("value_3 = 33"));
    }

    #[test]
    fn artifact_pane_effective_view_mode_clamps_unsupported_modes() {
        assert_eq!(
            ArtifactPaneState::effective_view_mode(ArtifactViewMode::UnifiedDiff, false, false),
            ArtifactViewMode::Code
        );
        assert_eq!(
            ArtifactPaneState::effective_view_mode(ArtifactViewMode::SplitDiff, false, true),
            ArtifactViewMode::Code
        );
        assert_eq!(
            ArtifactPaneState::effective_view_mode(ArtifactViewMode::Preview, true, false),
            ArtifactViewMode::Code
        );
        assert_eq!(
            ArtifactPaneState::effective_view_mode(ArtifactViewMode::SplitDiff, true, false),
            ArtifactViewMode::SplitDiff
        );
        assert_eq!(
            ArtifactPaneState::effective_view_mode(ArtifactViewMode::Preview, false, true),
            ArtifactViewMode::Preview
        );
    }

    #[test]
    fn resync_targets_in_flight_selection_before_active_conversation() {
        let active = Conversation::new("Active");
        let active_id = active.id;
        let pending_id = ConversationId::new();
        let mut state = ShaleUiState {
            multi_window_scoped: true,
            ..ShaleUiState::default()
        };
        assert_eq!(state.resync_conversation_id(), None);

        state.active_tree = Some(ConversationTree::new(active));
        assert_eq!(state.resync_conversation_id(), Some(active_id));

        state.pending_conversation_id = Some(pending_id);
        assert_eq!(state.resync_conversation_id(), Some(pending_id));

        // The engine never loads a deleted conversation, so stop waiting for it.
        state.apply_core_event(CoreEvent::ConversationDeleted {
            conversation_id: pending_id,
        });
        assert_eq!(state.pending_conversation_id, None);
        assert_eq!(state.resync_conversation_id(), Some(active_id));
    }

    #[test]
    fn failed_load_lets_resync_refresh_the_open_conversation() {
        let active = Conversation::new("Active");
        let active_id = active.id;
        let pending_id = ConversationId::new();
        let mut state = ShaleUiState {
            multi_window_scoped: true,
            active_tree: Some(ConversationTree::new(active)),
            pending_conversation_id: Some(pending_id),
            ..ShaleUiState::default()
        };

        // The failure of an older selection must not cancel the current one.
        state.apply_core_event(CoreEvent::ConversationLoadFailed {
            window_id: None,
            conversation_id: ConversationId::new(),
        });
        assert_eq!(state.resync_conversation_id(), Some(pending_id));

        state.apply_core_event(CoreEvent::ConversationLoadFailed {
            window_id: None,
            conversation_id: pending_id,
        });
        assert_eq!(state.pending_conversation_id, None);
        assert_eq!(state.resync_conversation_id(), Some(active_id));
    }

    #[test]
    fn open_conversation_skipped_by_a_resync_is_reloaded_once_the_wait_ends() {
        let active = Conversation::new("Active");
        let active_id = active.id;
        let pending = Conversation::new("Pending");
        let pending_id = pending.id;
        let lagged = || {
            let mut state = ShaleUiState {
                multi_window_scoped: true,
                active_tree: Some(ConversationTree::new(active.clone())),
                pending_conversation_id: Some(pending_id),
                ..ShaleUiState::default()
            };
            assert_eq!(state.begin_lag_resync(), Some(pending_id));
            assert_eq!(state.take_deferred_resync(), None, "still waiting");
            state
        };
        let load_failed = || CoreEvent::ConversationLoadFailed {
            window_id: None,
            conversation_id: pending_id,
        };

        let mut state = lagged();
        state.apply_core_event(load_failed());
        assert_eq!(state.take_deferred_resync(), Some(active_id));
        assert_eq!(state.take_deferred_resync(), None, "reloaded only once");

        let mut state = lagged();
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(ConversationTree::new(pending)),
        });
        assert_eq!(state.take_deferred_resync(), None, "another chat is open");

        // Reloading the open chat does not end the wait for a new one.
        let mut state = lagged();
        state.pending_create_request_id = Some(1);
        state.apply_core_event(load_failed());
        assert_eq!(state.take_deferred_resync(), Some(active_id));

        // The usual resync reloads the open chat itself, so nothing is left to do.
        let mut state = lagged();
        state.pending_conversation_id = None;
        assert_eq!(state.begin_lag_resync(), Some(active_id));
        assert_eq!(state.take_deferred_resync(), None);
    }

    #[test]
    fn multi_window_blank_window_does_not_hijack_and_preserves_local_layout() {
        let conv_a = Conversation::new("Window 1 Thread");
        let conv_a_id = conv_a.id;
        let tree_a = ConversationTree::new(conv_a);

        let conv_b = Conversation::new("Window 2 Thread");
        let conv_b_id = conv_b.id;
        let tree_b = ConversationTree::new(conv_b);

        // Blank secondary window: multi_window_scoped = true, accept_initial_conversation = false.
        let mut blank_secondary = ShaleUiState {
            multi_window_scoped: true,
            accept_initial_conversation: false,
            ..ShaleUiState::default()
        };

        // Clicking a conversation in Window 1 emits ConversationLoaded(tree_a);
        // blank Window 2 must NOT hijack it.
        blank_secondary.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_a.clone()),
        });
        assert!(
            blank_secondary.active_tree.is_none(),
            "blank secondary window must not hijack ConversationLoaded from another window"
        );

        // Explicit request from Window 2 succeeds.
        blank_secondary.pending_conversation_id = Some(conv_b_id);
        blank_secondary.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_b),
        });
        assert_eq!(blank_secondary.active_conversation_id(), Some(conv_b_id));

        // Primary window accepts the initial bootstrap ConversationLoaded once, then ignores
        // unrequested ConversationLoaded broadcasts from other windows.
        let mut primary = ShaleUiState {
            multi_window_scoped: true,
            accept_initial_conversation: true,
            ..ShaleUiState::default()
        };
        primary.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_a),
        });
        assert_eq!(primary.active_conversation_id(), Some(conv_a_id));
        assert!(!primary.accept_initial_conversation);

        // Initial PreferencesLoaded hydrates layout; subsequent broadcast from another window's
        // SyncWindowState must preserve local sidebar/inspector collapse state.
        let initial_prefs = AppPreferences {
            sidebar_collapsed: false,
            inspector_collapsed: false,
            ..Default::default()
        };
        primary.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: initial_prefs,
        });
        assert!(!primary.sidebar_collapsed);
        assert!(!primary.inspector_collapsed);

        // User collapses sidebar and inspector locally in Window 1.
        primary.sidebar_collapsed = true;
        primary.inspector_collapsed = true;

        let broadcast_prefs = AppPreferences {
            sidebar_collapsed: false,
            inspector_collapsed: false,
            always_visible_focus_rings: true,
            ..Default::default()
        };
        primary.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: broadcast_prefs,
        });
        assert!(
            primary.sidebar_collapsed,
            "PreferencesLoaded broadcast must not clobber local sidebar_collapsed"
        );
        assert!(
            primary.inspector_collapsed,
            "PreferencesLoaded broadcast must not clobber local inspector_collapsed"
        );
        assert!(
            primary.always_visible_focus_rings,
            "global accessibility preferences must still sync"
        );
    }

    #[test]
    fn saving_preferences_reports_only_what_changed_since_they_were_loaded() {
        let saved = |state: &mut ShaleUiState| match state.save_preferences_command() {
            AppCommand::SavePreferences { preferences, base } => (preferences, *base.unwrap()),
            other => panic!("unexpected command {other:?}"),
        };
        let mut state = ShaleUiState::default();
        state.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: AppPreferences {
                monthly_budget_usd: 50.0,
                ..Default::default()
            },
        });
        state.sidebar_collapsed = true;
        let (first, base) = saved(&mut state);
        assert!(first.sidebar_collapsed && !base.sidebar_collapsed);
        assert_eq!(
            AppPreferences {
                sidebar_collapsed: false,
                ..first.clone()
            },
            base
        );

        // Undoing a change before the engine has answered is a change as well.
        state.sidebar_collapsed = false;
        let (second, base) = saved(&mut state);
        assert!(!second.sidebar_collapsed);
        assert_eq!(base, first);
    }

    #[test]
    fn multi_window_promote_loads_in_initiating_window_without_hijacking_other_windows() {
        let win2_conv = Conversation::new("Window 2 Existing Chat");
        let win2_conv_id = win2_conv.id;
        let win2_tree = ConversationTree::new(win2_conv);

        let unrelated_conv = Conversation::new("Unrelated Other Window Click");
        let unrelated_tree = ConversationTree::new(unrelated_conv);

        // Window 1 starts blank after empty-store bootstrap (`accept_initial_conversation = false`).
        let mut win1 = ShaleUiState {
            multi_window_scoped: true,
            accept_initial_conversation: false,
            ..ShaleUiState::default()
        };
        // Window 2 already displays its own active conversation.
        let mut win2 = ShaleUiState {
            multi_window_scoped: true,
            accept_initial_conversation: false,
            active_tree: Some(win2_tree),
            ..ShaleUiState::default()
        };

        // 1. Arena "Continue in chat" from blank Window 1 pre-allocates `arena_id`.
        let arena_id = ConversationId::new();
        win1.pending_conversation_id = Some(arena_id);

        // An unrelated ConversationLoaded arriving before `arena_id` must be ignored
        // and must NOT clear `pending_conversation_id`.
        win1.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(unrelated_tree.clone()),
        });
        win2.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(unrelated_tree),
        });
        assert!(win1.active_tree.is_none());
        assert_eq!(win1.pending_conversation_id, Some(arena_id));
        assert_eq!(win2.active_conversation_id(), Some(win2_conv_id));

        let mut arena_conv = Conversation::new("Compare four models");
        arena_conv.id = arena_id;
        let mut arena_tree = ConversationTree::new(arena_conv);
        let u1 = arena_tree
            .insert_message(Message::user(arena_id, None, "Compare four models"))
            .unwrap();
        arena_tree
            .insert_message(Message::assistant(
                arena_id,
                Some(u1),
                ProviderKind::OpenAi,
                "gpt-4.1",
                "Winning arena answer.",
                MessageStatus::Complete,
            ))
            .unwrap();
        let arena_summary = ConversationSummary {
            id: arena_id,
            title: "Compare four models".into(),
            folder_id: None,
            pinned: false,
            preset_id: None,
            created_at: arena_tree.conversation().created_at,
            updated_at: arena_tree.conversation().updated_at,
            message_count: 2,
            preview: Some("Winning arena answer.".into()),
        };

        let eff1 = win1.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(arena_tree.clone()),
        });
        win1.apply_core_event(CoreEvent::ConversationSummaryUpdated {
            summary: arena_summary.clone(),
        });
        win2.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(arena_tree),
        });
        win2.apply_core_event(CoreEvent::ConversationSummaryUpdated {
            summary: arena_summary,
        });

        assert_eq!(win1.active_conversation_id(), Some(arena_id));
        assert_eq!(win1.pending_conversation_id, None);
        assert_eq!(win1.active_message_count(), 2);
        assert_eq!(eff1.reset_scroller, Some(2));
        assert!(eff1.scroll_to_end);
        assert!(win1.conversations.iter().any(|c| c.id == arena_id));
        assert_eq!(
            win2.active_conversation_id(),
            Some(win2_conv_id),
            "second window must retain its own conversation on broadcast promotion"
        );
        assert!(win2.conversations.iter().any(|c| c.id == arena_id));

        // 2. Quick Ask "Open in full chat" from non-blank Window 1 replaces the old conversation.
        let qa_id = ConversationId::new();
        win1.pending_conversation_id = Some(qa_id);
        let mut qa_conv = Conversation::new("Explain WAL checkpoints");
        qa_conv.id = qa_id;
        let mut qa_tree = ConversationTree::new(qa_conv);
        let u2 = qa_tree
            .insert_message(Message::user(qa_id, None, "Explain WAL checkpoints"))
            .unwrap();
        qa_tree
            .insert_message(Message::assistant(
                qa_id,
                Some(u2),
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                "Checkpoints copy frames back to the main DB.",
                MessageStatus::Complete,
            ))
            .unwrap();
        let qa_summary = ConversationSummary {
            id: qa_id,
            title: "Explain WAL checkpoints".into(),
            folder_id: None,
            pinned: false,
            preset_id: None,
            created_at: qa_tree.conversation().created_at,
            updated_at: qa_tree.conversation().updated_at,
            message_count: 2,
            preview: Some("Checkpoints copy frames back to the main DB.".into()),
        };

        let eff2 = win1.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(qa_tree.clone()),
        });
        win1.apply_core_event(CoreEvent::ConversationSummaryUpdated {
            summary: qa_summary.clone(),
        });
        win2.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(qa_tree),
        });
        win2.apply_core_event(CoreEvent::ConversationSummaryUpdated {
            summary: qa_summary,
        });

        assert_eq!(win1.active_conversation_id(), Some(qa_id));
        assert_eq!(win1.pending_conversation_id, None);
        assert_eq!(eff2.reset_scroller, Some(2));
        assert!(eff2.scroll_to_end);
        assert_eq!(
            win1.active_tree.as_ref().unwrap().current_active_path()[1].content,
            "Checkpoints copy frames back to the main DB."
        );
        assert_eq!(
            win2.active_conversation_id(),
            Some(win2_conv_id),
            "second window must still retain its own conversation after second promotion"
        );
    }

    #[test]
    fn zoom_scale_steps_in_5_percent_increments_across_85_to_140() {
        let mut state = ShaleUiState::default();
        assert!((state.ui_font_scale - 1.0).abs() < 1e-6);

        // Step up in 5% increments all the way to 140%.
        for expected_pct in [105, 110, 115, 120, 125, 130, 135, 140] {
            state.step_ui_font_scale(0.05);
            let actual_pct = (state.ui_font_scale * 100.0).round() as u32;
            assert_eq!(actual_pct, expected_pct);
        }
        // Further zoom-in clamps cleanly at 140%.
        state.step_ui_font_scale(0.05);
        assert_eq!((state.ui_font_scale * 100.0).round() as u32, 140);

        // Zooming out from persisted 1.40 steps cleanly to 135% (not 121%).
        state.step_ui_font_scale(-0.05);
        assert_eq!((state.ui_font_scale * 100.0).round() as u32, 135);

        // Step down to 85% and verify lower clamp.
        state.set_ui_font_scale(0.90);
        state.step_ui_font_scale(-0.05);
        assert_eq!((state.ui_font_scale * 100.0).round() as u32, 85);
        state.step_ui_font_scale(-0.05);
        assert_eq!((state.ui_font_scale * 100.0).round() as u32, 85);
    }

    #[test]
    fn compaction_in_progress_clears_on_failure_delete_and_switch_without_view_hijack() {
        let mut state = ShaleUiState::default();
        let conv_a = Conversation::new("Thread A");
        let conv_a_id = conv_a.id;
        let tree_a = ConversationTree::from_messages(
            conv_a.clone(),
            vec![Message::user(conv_a_id, None, "Hello A")],
        )
        .expect("tree A");
        let conv_b = Conversation::new("Thread B");
        let conv_b_id = conv_b.id;
        let tree_b = ConversationTree::from_messages(
            conv_b,
            vec![Message::user(conv_b_id, None, "Hello B")],
        )
        .expect("tree B");

        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_a),
        });
        state.begin_compaction(conv_a_id);
        assert!(state.compaction_in_progress);

        // Failure event always clears compaction_in_progress.
        state.apply_core_event(CoreEvent::BranchCompactionFailed {
            conversation_id: conv_a_id,
            reason: "store error".into(),
        });
        assert!(!state.compaction_in_progress);
        assert_eq!(state.compacting_conversation_id, None);

        // Switching to Thread B while Thread A is compacting unlocks Thread B, and
        // incremental compaction events for Thread A do not hijack Thread B's view.
        state.begin_compaction(conv_a_id);
        assert!(state.compaction_in_progress);
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_b),
        });
        assert!(!state.compaction_in_progress);
        assert_eq!(state.compacting_conversation_id, Some(conv_a_id));

        let summary_a = Message::system(conv_a_id, None, "Summary of A");
        let summary_a_id = summary_a.id;
        state.apply_core_event(CoreEvent::MessageAdded {
            conversation_id: conv_a_id,
            message: Box::new(summary_a),
        });
        state.apply_core_event(CoreEvent::ConversationUpdated {
            conversation: conv_a,
        });
        state.apply_core_event(CoreEvent::BranchCompacted {
            conversation_id: conv_a_id,
            summary_message_id: summary_a_id,
            compacted_count: 1,
            tokens_before: 100,
            tokens_after: 20,
        });
        assert_eq!(
            state.active_tree.as_ref().map(|t| t.conversation().id),
            Some(conv_b_id),
            "compacting background Thread A must not hijack active Thread B"
        );
        assert!(!state.compaction_in_progress);
        assert_eq!(state.compacting_conversation_id, None);

        // Deleting a compacting conversation clears compaction_in_progress.
        state.begin_compaction(conv_b_id);
        assert!(state.compaction_in_progress);
        state.apply_core_event(CoreEvent::ConversationDeleted {
            conversation_id: conv_b_id,
        });
        assert!(!state.compaction_in_progress);
        assert_eq!(state.compacting_conversation_id, None);
    }

    #[test]
    fn message_edit_ends_when_a_reload_drops_the_target_message() {
        let conv = Conversation::new("Edit target");
        let bare_tree = ConversationTree::new(conv.clone());
        let msg = Message::user(conv.id, None, "original prompt");
        let msg_id = msg.id;
        let mut tree = ConversationTree::new(conv);
        tree.insert_message(msg).unwrap();
        let mut state = ShaleUiState {
            active_tree: Some(tree.clone()),
            ..ShaleUiState::default()
        };

        assert_eq!(state.begin_message_edit(MessageId::new(), "draft"), None);
        assert_eq!(state.editing_message_id, None);
        assert_eq!(
            state.begin_message_edit(msg_id, "draft").as_deref(),
            Some("original prompt")
        );

        // A merge of synced changes reloads the chat although an edit is open.
        let conversation_id = tree.conversation().id;
        let synced = state.apply_core_event(CoreEvent::ConversationsSynced {
            conversation_ids: vec![conversation_id],
        });
        assert_eq!(synced.reload_conversation, Some(conversation_id));
        let kept = state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });
        assert_eq!(kept.restore_composer_text, None);
        assert_eq!(state.editing_message_id, Some(msg_id));

        let ended = state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(bare_tree),
        });
        assert_eq!(ended.restore_composer_text.as_deref(), Some("draft"));
        assert_eq!(state.editing_message_id, None);
        assert_eq!(state.end_message_edit(), None);
    }

    #[test]
    fn synced_changes_do_not_undo_a_newer_selection() {
        let shown = Conversation::new("On screen");
        let shown_id = shown.id;
        let clicked_id = ConversationId::new();
        let mut state = ShaleUiState {
            active_tree: Some(ConversationTree::new(shown)),
            ..ShaleUiState::default()
        };
        let reloaded = |state: &mut ShaleUiState, conversation_ids: &[ConversationId]| {
            let event = CoreEvent::ConversationsSynced {
                conversation_ids: conversation_ids.to_vec(),
            };
            state.apply_core_event(event).reload_conversation
        };
        assert_eq!(reloaded(&mut state, &[shown_id]), Some(shown_id));

        // Another chat was clicked and is still loading.
        state.pending_conversation_id = Some(clicked_id);
        assert_eq!(reloaded(&mut state, &[shown_id]), None);
        assert_eq!(
            reloaded(&mut state, &[shown_id, clicked_id]),
            Some(clicked_id)
        );

        // A new chat is being created.
        state.begin_create_conversation();
        assert_eq!(reloaded(&mut state, &[shown_id, clicked_id]), None);
    }

    #[test]
    fn url_pages_arriving_around_a_message_edit_stay_with_the_text_that_requested_them() {
        let window_id = WindowId::new();
        let page_ready = |url: &str| CoreEvent::ContextAttachmentReady {
            window_id,
            target: None,
            attachment: Attachment {
                id: AttachmentId::new(),
                name: url.into(),
                mime_type: "text/plain".into(),
                kind: AttachmentKind::TextSnippet,
                size_bytes: 4,
                path: Some(url.into()),
                data_base64: Some("cGFnZQ==".into()),
            },
            source_url: Some(url.into()),
        };
        let page_failed = |url: &str| CoreEvent::ContextAttachmentFailed {
            window_id,
            label: url.into(),
            error: "timed out".into(),
            source_url: Some(url.into()),
        };
        let staged = |state: &ShaleUiState| -> Vec<String> {
            state
                .composer_attachments
                .iter()
                .map(|a| a.name.clone())
                .collect()
        };
        let conv = Conversation::new("Slow pages");
        let msg = Message::user(conv.id, None, "original prompt");
        let msg_id = msg.id;
        let mut tree = ConversationTree::new(conv);
        tree.insert_message(msg).unwrap();
        let mut state = ShaleUiState {
            window_id,
            active_tree: Some(tree),
            pending_url_fetches: vec!["draft".into(), "broken".into(), "slow".into()],
            ..ShaleUiState::default()
        };

        assert!(state.begin_message_edit(msg_id, "draft text").is_some());
        assert!(state.pending_url_fetches.is_empty());
        state.pending_url_fetches = vec!["edit".into(), "late edit".into()];
        for event in [
            page_ready("draft"),
            page_failed("broken"),
            page_ready("edit"),
        ] {
            let _ = state.apply_core_event(event);
        }
        assert_eq!(staged(&state), ["edit"]);
        assert_eq!(state.pending_url_fetches, ["late edit"]);

        // The draft gets its own page back and still waits for the slow one; the edit's
        // unfinished page is dropped with the edit.
        assert_eq!(state.end_message_edit().as_deref(), Some("draft text"));
        assert_eq!(staged(&state), ["draft"]);
        assert_eq!(state.pending_url_fetches, ["slow"]);
        for event in [page_ready("late edit"), page_ready("slow")] {
            let _ = state.apply_core_event(event);
        }
        assert_eq!(staged(&state), ["draft", "slow"]);
        assert!(state.pending_url_fetches.is_empty());
    }

    fn test_image(name: &str, bytes: usize) -> Attachment {
        Attachment {
            id: AttachmentId::new(),
            name: name.into(),
            mime_type: "image/png".into(),
            kind: AttachmentKind::Image,
            size_bytes: bytes as u64,
            path: None,
            data_base64: Some("A".repeat(bytes.div_ceil(3) * 4)),
        }
    }

    #[test]
    fn images_over_the_request_limit_are_refused_with_one_notification() {
        let mut state = ShaleUiState {
            active_provider: ProviderKind::OpenRouter,
            ..ShaleUiState::default()
        };
        for index in 0..150 {
            let _ = state.apply_core_event(CoreEvent::ContextAttachmentReady {
                target: None,
                window_id: state.window_id,
                attachment: test_image(&format!("shot-{index}.png"), 30),
                source_url: None,
            });
        }
        assert_eq!(state.composer_attachments.len(), 100);
        assert_eq!(state.notifications.len(), 1);
        let message = &state.notifications[0].message;
        assert!(message.contains("`shot-100.png`"), "{message}");
        assert!(message.contains("47 more"), "{message}");
        assert!(message.contains("at most 100 images"), "{message}");
    }

    #[test]
    fn composer_warns_when_images_push_older_ones_out_of_the_request() {
        let conversation = Conversation::new("Images");
        let mut earlier = Message::user(conversation.id, None, "Look");
        earlier.attachments = vec![test_image("old.png", 3_000_000); 4];
        let earlier_id = earlier.id;
        let mut tree = ConversationTree::new(conversation);
        tree.insert_message(earlier).expect("message");
        let mut state = ShaleUiState {
            active_provider: ProviderKind::Google,
            active_tree: Some(tree),
            ..ShaleUiState::default()
        };
        state.rebuild_active_path_cache();
        assert_eq!(state.composer_image_total(), None);

        // A message without images also sends the earlier ones again.
        state.active_provider = ProviderKind::OpenRouter;
        let tree = state.active_tree.as_mut().expect("tree");
        let mut many = Message::user(tree.conversation().id, Some(earlier_id), "More");
        many.attachments = vec![test_image("small.png", 30); 100];
        let many_id = tree.insert_message(many).expect("message");
        state.rebuild_active_path_cache();
        let total = state.composer_image_total().expect("a warning");
        assert_eq!((total.count, total.is_over_limit), (0, true));
        // An Arena session stays set after the user goes back to the chat.
        let column = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default());
        state.arena_session = Some(ArenaSession::new("Compare", vec![column]).expect("session"));
        assert_eq!(state.composer_image_total(), Some(total));
        state.active_provider = ProviderKind::OpenAi;
        assert_eq!(state.composer_image_total(), None);
        // Only the images before an edited message are sent with it.
        state.active_provider = ProviderKind::OpenRouter;
        state.editing_message_id = Some(many_id);
        assert_eq!(state.composer_image_total(), None);

        state.active_provider = ProviderKind::Google;
        assert!(state.attach_to_composer(test_image("new.png", 3_000_000)));
        let total = state.composer_image_total().expect("an image");
        assert_eq!((total.count, total.size_bytes), (1, 3_000_000));
        assert!(
            total.is_over_limit,
            "20 MB of base64 with the earlier images"
        );

        // An edit replaces the earlier message, so its images are not sent next to the new ones.
        state.editing_message_id = Some(earlier_id);
        assert!(
            !state
                .composer_image_total()
                .expect("an image")
                .is_over_limit
        );

        state.editing_message_id = None;
        state.active_provider = ProviderKind::OpenAi;
        assert!(
            !state
                .composer_image_total()
                .expect("an image")
                .is_over_limit
        );
    }

    #[test]
    fn next_turn_context_budget_uses_cached_history_tokens_and_prefers_model_params_system_prompt()
    {
        let mut state = ShaleUiState::default();
        let conv = Conversation::new("Budget Cache Thread");
        let conv_id = conv.id;
        let u1 = Message::user(conv_id, None, "Explain Rust async cancellation in detail.");
        let a1 = Message::assistant(
            conv_id,
            Some(u1.id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "",
            MessageStatus::Streaming,
        );
        let a1_id = a1.id;
        let tree = ConversationTree::from_messages(conv, vec![u1, a1]).expect("tree");

        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });
        let rebuilds_before = state.active_path_cache_rebuilds();

        let b1 = state.next_turn_context_budget("short draft");
        let b2 = state.next_turn_context_budget("much longer follow-up draft prompt text here");
        assert_eq!(
            state.active_path_cache_rebuilds(),
            rebuilds_before,
            "next_turn_context_budget must read cached history_tokens without rebuilding ActivePathCache"
        );
        assert_eq!(b1.breakdown.history_tokens, b2.breakdown.history_tokens);
        assert!(b2.breakdown.draft_tokens > b1.breakdown.draft_tokens);

        // StreamDelta updates cached history_tokens incrementally without rebuilding ActivePathCache.
        state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: a1_id,
            text_delta: "Cancellation drops the Future cleanly at the next await point.".into(),
            reasoning_delta: Some("Let me think carefully about Rust futures.".into()),
        });
        let during_stream = state.next_turn_context_budget("");
        assert_eq!(state.active_path_cache_rebuilds(), rebuilds_before);
        assert!(during_stream.breakdown.history_tokens > b1.breakdown.history_tokens);

        // StreamFinished excludes completed reasoning from next-turn history_tokens.
        state.apply_core_event(CoreEvent::StreamFinished {
            conversation_id: conv_id,
            message_id: a1_id,
            usage: None,
            latency: None,
            pricing: None,
            status: MessageStatus::Complete,
        });
        let after_stream = state.next_turn_context_budget("");
        assert_eq!(state.active_path_cache_rebuilds(), rebuilds_before);
        assert!(after_stream.breakdown.history_tokens < during_stream.breakdown.history_tokens);

        // model_params.system_prompt takes precedence over active_preset().system_prompt.
        state.active_preset_id = state.presets.first().map(|p| p.id);
        state.model_params.system_prompt = Some(
            "Custom per-thread system prompt that is significantly longer than a default preset."
                .repeat(10),
        );
        let with_custom = state.next_turn_context_budget("");
        state.model_params.system_prompt = None;
        let with_preset = state.next_turn_context_budget("");
        assert!(
            with_custom.breakdown.system_tokens > with_preset.breakdown.system_tokens,
            "model_params.system_prompt must be reflected in next_turn_context_budget"
        );
    }

    #[test]
    fn context_budget_counts_tools_knowledge_images_and_reserved_output() {
        let mut state = ShaleUiState::loaded();
        state.select_model(ProviderKind::OpenAi, "gpt-4o");
        state.model_params = ModelParams::default();
        state.models = vec![ModelInfo {
            id: "gpt-4o".into(),
            provider_kind: ProviderKind::OpenAi,
            display_name: "GPT-4o".into(),
            context_window: 128_000,
            max_output_tokens: 16_384,
            supports_vision: Some(true),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        }];
        let conversation = Conversation::new("Gauge");
        let mut message = Message::user(conversation.id, None, "What is this?");
        let image_id = AttachmentId::new();
        message.attachments.push(Attachment {
            id: image_id,
            name: "shot.png".into(),
            mime_type: "image/png".into(),
            kind: AttachmentKind::Image,
            size_bytes: 1,
            path: None,
            data_base64: Some("AAAA".into()),
        });
        state.apply_core_event(CoreEvent::TokensMeasured(TokenMeasurement::Images {
            sizes: vec![(
                image_id,
                ImageSize {
                    width: 2_560,
                    height: 1_600,
                },
            )],
        }));
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(
                ConversationTree::from_messages(conversation, vec![message]).expect("tree"),
            ),
        });

        let base = state.next_turn_context_budget("draft");
        assert_eq!(base.limit_tokens, 128_000);
        assert!((1_105..1_200).contains(&base.breakdown.history_tokens));
        assert_eq!(base.breakdown.history_tokens, state.active_history_tokens());

        // Asking again, as every frame does, does not compute the budget again.
        let computations = state.context_gauge.computations();
        for _ in 0..3 {
            assert_eq!(state.next_turn_context_budget("draft"), base);
        }
        assert_eq!(state.context_gauge.computations(), computations);

        state.apply_core_event(CoreEvent::TokensMeasured(TokenMeasurement::ToolSchemas {
            tokens: 12_000,
        }));
        let with_tools = state.next_turn_context_budget("draft");
        assert_eq!(with_tools.used_tokens, base.used_tokens + 12_000);

        // A folder without indexed text adds nothing to the request.
        state.knowledge_rag_enabled = true;
        state.knowledge_folders = vec![KnowledgeFolder {
            id: "docs".into(),
            name: "docs".into(),
            path: "./docs".into(),
            indexed_files: 0,
            chunk_count: 0,
            semantic_chunk_count: None,
            enabled: true,
            index_report: None,
            index_state: KnowledgeIndexState::Ready,
            last_indexed_at: None,
            storage_bytes: None,
        }];
        assert_eq!(state.next_turn_context_budget("draft"), with_tools);
        state.knowledge_folders[0].chunk_count = 9;
        let with_knowledge = state.next_turn_context_budget("draft");
        assert_eq!(
            with_knowledge.used_tokens,
            with_tools.used_tokens + shale_core::KNOWLEDGE_RESERVE_TOKENS
        );

        state.model_params.max_tokens = Some(8_000);
        let with_reserve = state.next_turn_context_budget("draft");
        assert_eq!(with_reserve.limit_tokens, 120_000);
        assert!(with_reserve.utilization_pct > with_knowledge.utilization_pct);

        // The provider counted a quarter more than the estimate.
        state.apply_core_event(CoreEvent::TokensMeasured(TokenMeasurement::Request {
            conversation_id: ConversationId::new(),
            message_id: MessageId::new(),
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            estimated_tokens: 10_000,
            reported_input_tokens: 12_500,
        }));
        let calibrated = state.next_turn_context_budget("draft");
        assert_eq!(calibrated.breakdown.tools_tokens, 15_000);

        // The same image costs more on another model, without a new scan of the path.
        let rebuilds = state.active_path_cache_rebuilds();
        let on_openai = state.active_history_tokens();
        state.select_model(ProviderKind::Anthropic, "claude-opus-5-6");
        assert!(state.active_history_tokens() > on_openai + 3_000);
        assert_eq!(state.active_path_cache_rebuilds(), rebuilds);
    }

    #[test]
    fn a_picture_or_a_cheap_reply_does_not_shrink_a_large_paste() {
        const MODEL: &str = "mistralai/mistral-small-3.2-24b-instruct";
        let provider = ProviderKind::OpenRouter;
        let mut state = ShaleUiState::loaded();
        state.select_model(provider, MODEL);
        state.model_params = ModelParams::default();
        state.models = vec![ModelInfo {
            id: MODEL.into(),
            provider_kind: provider,
            display_name: MODEL.into(),
            context_window: 131_072,
            max_output_tokens: 16_384,
            supports_vision: Some(true),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        }];
        let conversation = Conversation::new("Log");
        let conversation_id = conversation.id;
        let question = Message::user(conversation_id, None, "word ".repeat(4_000));
        let reply = Message::assistant(
            conversation_id,
            Some(question.id),
            provider,
            MODEL,
            "Done.",
            MessageStatus::Complete,
        );
        let reply_id = reply.id;
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(
                ConversationTree::from_messages(conversation, vec![question, reply]).expect("tree"),
            ),
        });
        let estimated_tokens = state.next_turn_context_budget("").used_tokens;
        let measured = |message_id| {
            CoreEvent::TokensMeasured(TokenMeasurement::Request {
                conversation_id,
                message_id,
                provider,
                model_id: MODEL.into(),
                estimated_tokens,
                reported_input_tokens: estimated_tokens as u64 / 2,
            })
        };

        // Measured on another branch: this path was never counted, so nothing is lowered.
        state.apply_core_event(measured(MessageId::new()));
        assert_eq!(
            state.next_turn_context_budget("").used_tokens,
            estimated_tokens
        );

        state.apply_core_event(measured(reply_id));
        let lowered = state.next_turn_context_budget("").used_tokens;
        assert!(lowered.abs_diff(estimated_tokens / 2) <= 2, "{lowered}");

        // The pasted log is new text. It must not be halved too.
        let log = "word ".repeat(140_000);
        let log_tokens = shale_core::estimate_tokens(&log);
        let with_log = state.next_turn_context_budget(&log);
        assert!(with_log.breakdown.draft_tokens >= log_tokens);
        assert_eq!(with_log.status, BudgetStatus::Critical);
    }

    #[test]
    fn chips_and_readout_agree_with_the_gauge() {
        let mut state = ShaleUiState::loaded();
        state.select_model(ProviderKind::OpenAi, "gpt-4o");
        let attachment = |kind, mime_type: &str, data: String| Attachment {
            id: AttachmentId::new(),
            name: "attached".into(),
            mime_type: mime_type.into(),
            kind,
            size_bytes: 1,
            path: None,
            data_base64: Some(data),
        };
        let log = shale_core::encode_base64("one line of a log file\n".repeat(500).as_bytes());
        state.composer_attachments = vec![
            attachment(AttachmentKind::TextSnippet, "text/plain", log),
            attachment(AttachmentKind::Image, "image/png", "AAAA".into()),
        ];
        let before = state.next_turn_estimate("Why does this fail?");
        state.apply_core_event(CoreEvent::TokensMeasured(TokenMeasurement::Request {
            conversation_id: ConversationId::new(),
            message_id: MessageId::new(),
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            estimated_tokens: 10_000,
            reported_input_tokens: 15_000,
        }));
        let after = state.next_turn_estimate("Why does this fail?");

        assert_eq!(after.attachment_tokens.len(), 2);
        assert!(after.attachment_tokens[0].abs_diff(before.attachment_tokens[0] * 3 / 2) <= 1);
        // The cost of a picture follows its own rule and not the ratio learned from text.
        assert_eq!(after.attachment_tokens[1], before.attachment_tokens[1]);
        let breakdown = after.budget.breakdown;
        assert_eq!(
            after.attachment_tokens.iter().sum::<usize>(),
            breakdown.attachment_tokens
        );
        let framing = breakdown.draft_tokens + breakdown.attachment_tokens
            - state.composer_token_estimate("Why does this fail?");
        assert!((5..=7).contains(&framing), "{framing}");

        state.composer_attachments.clear();
        assert_eq!(state.composer_token_estimate(""), 0);
    }

    /// Loads a two-message thread whose assistant reply is mid-stream with the given text.
    fn streaming_state(
        content: &str,
        reasoning: Option<&str>,
    ) -> (ShaleUiState, ConversationId, MessageId) {
        let conv = Conversation::new("Streaming tokens");
        let conv_id = conv.id;
        let user = Message::user(conv_id, None, "Explain incremental estimates.");
        let mut reply = Message::assistant(
            conv_id,
            Some(user.id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            content,
            MessageStatus::Streaming,
        );
        reply.reasoning = reasoning.map(str::to_owned);
        let reply_id = reply.id;
        let mut state = ShaleUiState::default();
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(ConversationTree::from_messages(conv, vec![user, reply]).expect("tree")),
        });
        (state, conv_id, reply_id)
    }

    fn rescanned_history_tokens(state: &ShaleUiState) -> usize {
        state
            .active_messages()
            .into_iter()
            .map(estimate_message_tokens)
            .sum()
    }

    #[test]
    fn stream_deltas_keep_history_tokens_equal_to_a_full_rescan() {
        let (mut state, conv_id, reply_id) = streaming_state("", None);
        let rebuilds = state.active_path_cache_rebuilds();

        // Deltas split words, digit runs, operators, indentation, and CRLF pairs.
        let deltas = [
            ("", Some("Consider the incremen")),
            ("", Some("talisation of 12")),
            ("inter", Some("3456 tokens.\r")),
            ("nationalization ", None),
            ("  ", Some("\n    done")),
            ("      let x =", None),
            ("= 1234", None),
            ("5678;\r", None),
            ("\n\u{fc}\u{e9}", None),
            ("\u{e8}\u{4e16}\u{754c}\u{1f980}", None),
        ];
        for (text, reasoning) in deltas {
            let effect = state.apply_core_event(CoreEvent::StreamDelta {
                conversation_id: conv_id,
                message_id: reply_id,
                text_delta: text.into(),
                reasoning_delta: reasoning.map(str::to_owned),
            });
            assert_eq!(effect.remeasure_row, Some(1));
            assert_eq!(
                state.active_history_tokens(),
                rescanned_history_tokens(&state),
                "history_tokens drifted after {text:?} / {reasoning:?}"
            );
        }
        assert_eq!(state.streaming_token_scans(), 1);

        // A delta that finds the cache stale must not be counted twice.
        state
            .active_tree
            .as_mut()
            .and_then(|tree| tree.get_mut(reply_id))
            .expect("reply")
            .content
            .push_str(" edited");
        state.invalidate_active_path_cache();
        let more = |text: &str| CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: reply_id,
            text_delta: text.into(),
            reasoning_delta: None,
        };
        state.apply_core_event(more(" and continued"));
        assert_eq!(
            state.active_history_tokens(),
            rescanned_history_tokens(&state)
        );
        assert_eq!(state.active_path_cache_rebuilds(), rebuilds + 1);

        // Finishing drops reasoning from the estimate; a late delta counts it again.
        state.apply_core_event(CoreEvent::StreamFinished {
            conversation_id: conv_id,
            message_id: reply_id,
            usage: None,
            latency: None,
            pricing: None,
            status: MessageStatus::Complete,
        });
        assert_eq!(
            state.active_history_tokens(),
            rescanned_history_tokens(&state)
        );
        state.apply_core_event(more(" late"));
        assert_eq!(
            state.active_history_tokens(),
            rescanned_history_tokens(&state)
        );
    }

    #[test]
    fn text_that_was_reasoning_moves_out_of_the_answer() {
        let (mut state, conv_id, reply_id) = streaming_state("Round 1\n\n", Some("Before. "));
        let delta = |text: &str| CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: reply_id,
            text_delta: text.into(),
            reasoning_delta: None,
        };
        state.apply_core_event(delta("step 1\nstep 2."));
        let shown = |state: &ShaleUiState| {
            let msg = state
                .active_tree
                .as_ref()
                .and_then(|tree| tree.get(reply_id))
                .expect("reply");
            (
                state
                    .message_content_shared(reply_id, &msg.content)
                    .to_string(),
                msg.reasoning.clone().unwrap_or_default(),
            )
        };
        assert_eq!(shown(&state).0, "Round 1\n\nstep 1\nstep 2.");
        state.in_chat_find_open = true;
        state.in_chat_find_query = "step 2".into();
        state.recompute_in_chat_find_matches();
        assert_eq!(
            state.in_chat_find_matches[0].field,
            InChatFindField::Content
        );

        let effect = state.apply_core_event(CoreEvent::StreamTextWasReasoning {
            conversation_id: conv_id,
            message_id: reply_id,
            content_start: "Round 1\n\n".len(),
        });
        assert_eq!(effect.remeasure_row, Some(1));
        assert_eq!(
            shown(&state),
            ("Round 1\n\n".into(), "Before. step 1\nstep 2.".into())
        );
        let [found] = state.in_chat_find_matches.as_slice() else {
            panic!("one match: {:?}", state.in_chat_find_matches);
        };
        assert_eq!(found.field, InChatFindField::Reasoning);
        assert_eq!(&shown(&state).1[found.start..found.end], "step 2");
        assert_eq!(
            state.active_history_tokens(),
            rescanned_history_tokens(&state)
        );

        state.apply_core_event(delta("Answer"));
        assert_eq!(shown(&state).0, "Round 1\n\nAnswer");
        assert_eq!(
            state.active_history_tokens(),
            rescanned_history_tokens(&state)
        );
    }

    #[test]
    fn stream_delta_cost_does_not_grow_with_message_length() {
        // Median time to apply one fixed-size delta to a reply that already holds `bytes` of
        // content and twice as much reasoning.
        let median_delta_time = |bytes: usize| {
            let text = "streamed words ".repeat(bytes / 15);
            let (mut state, conv_id, reply_id) = streaming_state(&text, Some(&text.repeat(2)));
            let mut apply = || {
                let event = CoreEvent::StreamDelta {
                    conversation_id: conv_id,
                    message_id: reply_id,
                    text_delta: "next words of the reply".into(),
                    reasoning_delta: Some("next words of the reasoning".into()),
                };
                let started = std::time::Instant::now();
                state.apply_core_event(event);
                started.elapsed()
            };
            // The first delta scans the existing text once to start the running estimate.
            apply();
            let mut samples: Vec<_> = (0..101).map(|_| apply()).collect();
            samples.sort_unstable();
            assert_eq!(state.streaming_token_scans(), 1);
            samples[samples.len() / 2]
        };

        let short = median_delta_time(1_000);
        let long = median_delta_time(1_000_000);
        println!("median StreamDelta: 3 KB reply {short:?}, 3 MB reply {long:?}");
        // Rescanning would make the long reply about 1000x slower (milliseconds per delta).
        // The fixed allowance absorbs scheduler noise on loaded CI runners.
        assert!(
            long < short * 10 + std::time::Duration::from_micros(500),
            "per-delta cost grew with message length: {short:?} -> {long:?}"
        );
    }

    #[test]
    fn composer_and_token_rate_use_the_core_token_estimator() {
        let mut state = ShaleUiState::default();
        for (text, chars_div_4) in [
            ("你好世界，今天天气很好，我们去公园散步吧。", 6),
            ("日本語のテキストを入力してください。これはテストです。", 7),
            ("Привет мир, это тестовое предложение.", 10),
            ("👨\u{200D}👩\u{200D}👧\u{200D}👦👍🏽🇯🇵", 3),
        ] {
            let estimate = state.composer_token_estimate(text);
            assert_eq!(estimate, shale_core::estimate_tokens(text));
            assert!(estimate > chars_div_4, "{text}: {estimate}");
            // The gauge on the same row adds only the message framing overhead.
            assert_eq!(
                state.next_turn_context_budget(text).breakdown.draft_tokens,
                estimate + shale_core::MESSAGE_OVERHEAD_TOKENS
            );
        }

        // 4 characters: one token by chars/4, four by the core estimator.
        let open = Conversation::new("Open");
        let conversation_id = open.id;
        state.active_tree = Some(ConversationTree::new(open));
        state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id,
            message_id: MessageId::new(),
            text_delta: "你好世界".into(),
            reasoning_delta: None,
        });
        assert_eq!(state.token_rate_samples.last().copied(), Some(4.0 * 22.0));
    }

    #[test]
    fn word_count_handles_scripts_without_spaces() {
        for (text, expected) in [
            ("", 0),
            (" \n\t", 0),
            // Spaced scripts keep plain whitespace-delimited counting.
            ("Hello world, don't stop - ever.", 6),
            ("Привет мир, это тест.", 4),
            ("naïve café — déjà-vu", 4),
            ("🚀 done", 2),
            ("你好世界", 4),
            ("你好，世界。", 4),
            ("こんにちは\u{3000}カタカナー", 10),
            ("한국어 단어", 5),
            // Marks belong to the character they modify.
            ("สวัสดี", 4),
            ("น้ำ", 1),
            ("か\u{3099}", 1),
            ("\u{1112}\u{1161}\u{11AB}", 1),
            ("ｶﾞ", 1),
            // Mixed tokens count Latin and digit runs once, and punctuation never.
            ("**你好**!", 2),
            ("使用Rust（2024版）编写", 7),
        ] {
            assert_eq!(word_count(text), expected, "{text:?}");
        }
        assert_eq!(word_count(&"漢".repeat(500)), 500);
    }

    #[test]
    fn message_text_counts_scan_only_changed_text() {
        let mut state = ShaleUiState::default();
        let conv = Conversation::new("Counts");
        let conv_id = conv.id;
        let reply = Message::assistant(
            conv_id,
            None,
            ProviderKind::OpenAiCompatible,
            "local-model",
            "你好",
            MessageStatus::Streaming,
        );
        let reply_id = reply.id;
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(ConversationTree::from_messages(conv, vec![reply]).expect("tree")),
        });
        let counts = |state: &ShaleUiState| {
            let tree = state.active_tree.as_ref().expect("tree");
            let content = &tree.get(reply_id).expect("reply").content;
            state.message_text_counts(reply_id, content)
        };
        let scans = |state: &ShaleUiState| state.message_text_cache.borrow().count_scans;

        for _frame in 0..10 {
            assert_eq!(
                counts(&state),
                MessageTextCounts {
                    words: 2,
                    tokens: 2
                }
            );
        }
        assert_eq!(scans(&state), 1);

        state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: reply_id,
            text_delta: "世界".into(),
            reasoning_delta: None,
        });
        assert_eq!(scans(&state), 1, "applying a delta must not scan the reply");
        for _frame in 0..10 {
            assert_eq!(
                counts(&state),
                MessageTextCounts {
                    words: 4,
                    tokens: 4
                }
            );
        }
        assert_eq!(scans(&state), 2);
    }

    #[test]
    fn message_text_cache_reuses_arc_buffers_and_bounds_entries() {
        let mut state = ShaleUiState::default();
        let conv1 = Conversation::new("Thread 1");
        let conv1_id = conv1.id;
        let u1 = Message::user(conv1_id, None, "Hello plain markdown");
        let u1_id = u1.id;
        let a1 = Message::assistant(
            conv1_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            DEFAULT_MODEL_ID,
            "Initial reply",
            MessageStatus::Streaming,
        );
        let a1_id = a1.id;
        let tree1 = ConversationTree::from_messages(conv1, vec![u1, a1]).expect("tree1");

        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree1),
        });

        let u1_first = {
            let msg = state
                .active_tree
                .as_ref()
                .and_then(|t| t.get(u1_id))
                .expect("u1");
            state.message_content_shared(u1_id, &msg.content)
        };
        let a1_first = {
            let msg = state
                .active_tree
                .as_ref()
                .and_then(|t| t.get(a1_id))
                .expect("a1");
            state.message_content_shared(a1_id, &msg.content)
        };
        assert_eq!(state.message_content_cache_allocations(), 2);

        // Repeated frame reads reuse the exact same Arc<str> pointer with zero allocations.
        let u1_second = {
            let msg = state
                .active_tree
                .as_ref()
                .and_then(|t| t.get(u1_id))
                .expect("u1");
            state.message_content_shared(u1_id, &msg.content)
        };
        let a1_second = {
            let msg = state
                .active_tree
                .as_ref()
                .and_then(|t| t.get(a1_id))
                .expect("a1");
            state.message_content_shared(a1_id, &msg.content)
        };
        assert!(Arc::ptr_eq(&u1_first, &u1_second));
        assert!(Arc::ptr_eq(&a1_first, &a1_second));
        assert_eq!(state.message_content_cache_allocations(), 2);

        // Reasoning-only delta must not reallocate cached content Arc<str>.
        state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id: conv1_id,
            message_id: a1_id,
            text_delta: String::new(),
            reasoning_delta: Some("thinking...".into()),
        });
        let a1_after_reasoning = {
            let msg = state
                .active_tree
                .as_ref()
                .and_then(|t| t.get(a1_id))
                .expect("a1");
            state.message_content_shared(a1_id, &msg.content)
        };
        assert!(Arc::ptr_eq(&a1_first, &a1_after_reasoning));
        assert_eq!(state.message_content_cache_allocations(), 2);

        // Non-empty text delta reallocates only the streaming message; sibling stays cached.
        state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id: conv1_id,
            message_id: a1_id,
            text_delta: " with more tokens.".into(),
            reasoning_delta: None,
        });
        let u1_after_delta = {
            let msg = state
                .active_tree
                .as_ref()
                .and_then(|t| t.get(u1_id))
                .expect("u1");
            state.message_content_shared(u1_id, &msg.content)
        };
        let a1_after_delta = {
            let msg = state
                .active_tree
                .as_ref()
                .and_then(|t| t.get(a1_id))
                .expect("a1");
            state.message_content_shared(a1_id, &msg.content)
        };
        assert!(Arc::ptr_eq(&u1_first, &u1_after_delta));
        assert!(!Arc::ptr_eq(&a1_first, &a1_after_delta));
        assert_eq!(a1_after_delta.as_ref(), "Initial reply with more tokens.");
        assert_eq!(state.message_content_cache_allocations(), 3);

        // Bounded eviction caps retained entries at MAX_CACHED_MESSAGE_TEXTS on long threads.
        for i in 0..(MAX_CACHED_MESSAGE_TEXTS + 32) {
            let id = MessageId::new();
            let text = format!("Plain message body {i}");
            let _ = state.message_content_shared(id, &text);
        }
        assert!(
            state.message_text_cache.borrow().entries.len() <= MAX_CACHED_MESSAGE_TEXTS,
            "message text cache must stay bounded at MAX_CACHED_MESSAGE_TEXTS"
        );

        // Switching conversations clears the cache.
        let conv2 = Conversation::new("Thread 2");
        let conv2_id = conv2.id;
        let u2 = Message::user(conv2_id, None, "Second conversation");
        let tree2 = ConversationTree::from_messages(conv2, vec![u2]).expect("tree2");
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree2),
        });
        assert!(state.message_text_cache.borrow().entries.is_empty());
    }

    fn test_text_attachment(name: &str, body: &str) -> Attachment {
        Attachment {
            id: AttachmentId::new(),
            kind: AttachmentKind::TextSnippet,
            name: name.to_owned(),
            mime_type: "text/plain".to_owned(),
            size_bytes: body.len() as u64,
            path: None,
            data_base64: Some(shale_core::encode_base64(body.as_bytes())),
        }
    }

    #[test]
    fn multi_window_concurrent_creates_correlate_pending_send_in_both_arrival_orders() {
        for deliver_b_first in [false, true] {
            let req_a = next_create_conversation_request_id();
            let req_b = next_create_conversation_request_id();
            assert_ne!(req_a, req_b);

            let att_a = test_text_attachment("notes_a.txt", "alpha context");
            let att_b = test_text_attachment("notes_b.txt", "beta context");

            let mut win_a = ShaleUiState {
                multi_window_scoped: true,
                accept_initial_conversation: false,
                pending_create_request_id: Some(req_a),
                pending_sends: vec![PendingSend {
                    request_id: req_a,
                    content: "First message for Window A".into(),
                    attachments: vec![att_a],
                    provider_id: None,
                    provider: ProviderKind::Anthropic,
                    model_id: DEFAULT_MODEL_ID.into(),
                    params: ModelParams::default(),
                    use_knowledge: false,
                    knowledge_overrides: HashMap::new(),
                }],
                ..ShaleUiState::default()
            };
            let mut win_b = ShaleUiState {
                multi_window_scoped: true,
                accept_initial_conversation: false,
                pending_create_request_id: Some(req_b),
                pending_sends: vec![PendingSend {
                    request_id: req_b,
                    content: "First message for Window B".into(),
                    attachments: vec![att_b],
                    provider_id: None,
                    provider: ProviderKind::OpenAi,
                    model_id: DEFAULT_OPENAI_MODEL_ID.into(),
                    params: ModelParams::default(),
                    use_knowledge: true,
                    knowledge_overrides: HashMap::new(),
                }],
                ..ShaleUiState::default()
            };

            let conv_a = Conversation::new("Window A Thread");
            let conv_a_id = conv_a.id;
            let tree_a = ConversationTree::new(conv_a);

            let conv_b = Conversation::new("Window B Thread");
            let conv_b_id = conv_b.id;
            let tree_b = ConversationTree::new(conv_b);

            // An unrelated ConversationLoaded arriving while both creates are in flight
            // must never hijack either window or flush either pending send.
            let unrelated_conv = Conversation::new("Unrelated Thread");
            let unrelated_msg = Message::user(unrelated_conv.id, None, "existing");
            let unrelated_tree =
                ConversationTree::from_messages(unrelated_conv, vec![unrelated_msg])
                    .expect("unrelated tree");
            let eff_u_a = win_a.apply_core_event(CoreEvent::ConversationLoaded {
                tree: Box::new(unrelated_tree.clone()),
            });
            let eff_u_b = win_b.apply_core_event(CoreEvent::ConversationLoaded {
                tree: Box::new(unrelated_tree),
            });
            assert!(eff_u_a.persist_knowledge_overrides.is_none());
            assert!(eff_u_b.persist_knowledge_overrides.is_none());
            assert_eq!(win_a.pending_sends.len(), 1);
            assert_eq!(win_b.pending_sends.len(), 1);
            assert!(win_a.active_tree.is_none());
            assert!(win_b.active_tree.is_none());

            let ev_a = CoreEvent::ConversationCreated {
                request_id: Some(req_a),
                tree: Box::new(tree_a),
            };
            let ev_b = CoreEvent::ConversationCreated {
                request_id: Some(req_b),
                tree: Box::new(tree_b),
            };

            let events = if deliver_b_first {
                vec![ev_b, ev_a]
            } else {
                vec![ev_a, ev_b]
            };

            // The engine has both messages already, so the windows only drop their copies.
            for ev in events {
                win_a.apply_core_event(ev.clone());
                win_b.apply_core_event(ev);
            }

            assert_eq!(win_a.active_conversation_id(), Some(conv_a_id));
            assert!(win_a.pending_sends.is_empty());
            assert!(win_a.pending_create_request_id.is_none());

            assert_eq!(win_b.active_conversation_id(), Some(conv_b_id));
            assert!(win_b.pending_sends.is_empty());
            assert!(win_b.pending_create_request_id.is_none());
        }
    }

    #[test]
    fn failed_create_restores_draft_and_unrelated_load_or_create_never_dispatches() {
        let req_fail = next_create_conversation_request_id();
        let req_other = next_create_conversation_request_id();
        let att_1 = test_text_attachment("spec.md", "design spec");
        let att_2 = test_text_attachment("trace.log", "stack trace");

        let mut win = ShaleUiState {
            multi_window_scoped: true,
            accept_initial_conversation: false,
            pending_create_request_id: Some(req_fail),
            pending_sends: vec![PendingSend {
                request_id: req_fail,
                content: "Draft that failed to persist".into(),
                attachments: vec![att_1.clone(), att_2.clone()],
                provider_id: None,
                provider: ProviderKind::Anthropic,
                model_id: DEFAULT_MODEL_ID.into(),
                params: ModelParams::default(),
                use_knowledge: false,
                knowledge_overrides: HashMap::new(),
            }],
            ..ShaleUiState::default()
        };

        // Failure for a different window's request must not touch this window's queued send.
        let eff_other_fail = win.apply_core_event(CoreEvent::ConversationCreateFailed {
            request_id: Some(req_other),
            error: "other window error".into(),
        });
        assert!(eff_other_fail.restore_failed_send.is_none());
        assert!(!win.pending_sends.is_empty());
        assert!(win.composer_attachments.is_empty());

        // Matching creation failure offers the draft text + attachments back and clears pending state.
        let eff_fail = win.apply_core_event(CoreEvent::ConversationCreateFailed {
            request_id: Some(req_fail),
            error: "SQLite constraint failed".into(),
        });
        assert_eq!(eff_fail.restore_failed_send, Some(req_fail));
        assert_eq!(win.failed_sends.len(), 1);
        assert_eq!(win.failed_sends[0].content, "Draft that failed to persist");
        assert_eq!(
            win.failed_sends[0].attachments,
            vec![att_1.clone(), att_2.clone()]
        );
        assert!(win.pending_sends.is_empty());
        assert!(win.pending_create_request_id.is_none());
        assert!(win.notifications.iter().any(|n| n.title == "Create Failed"));

        // Subsequent unrelated ConversationLoaded (even when explicitly opened) and
        // unrelated ConversationCreated must never take the kept message.
        let existing_conv = Conversation::new("Existing Thread");
        let existing_id = existing_conv.id;
        let existing_msg = Message::user(existing_id, None, "prior turn");
        let existing_tree =
            ConversationTree::from_messages(existing_conv, vec![existing_msg]).expect("existing");
        win.pending_conversation_id = Some(existing_id);
        win.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(existing_tree),
        });
        assert_eq!(win.active_conversation_id(), Some(existing_id));

        let other_tree = ConversationTree::new(Conversation::new("Other Window Chat"));
        win.apply_core_event(CoreEvent::ConversationCreated {
            request_id: Some(req_other),
            tree: Box::new(other_tree),
        });
        assert_eq!(win.active_conversation_id(), Some(existing_id));
        assert!(win.composer_attachments.is_empty());
        assert_eq!(win.failed_sends[0].attachments, vec![att_1, att_2]);
    }

    #[test]
    fn search_failure_is_reported_only_for_the_latest_search_of_its_window() {
        let mut searching = ShaleUiState::default();
        let mut other = ShaleUiState::default();
        let _ = searching.begin_global_search("alpha".into(), 50);
        let _ = searching.begin_global_search("alpha2".into(), 50);
        let failure = |request_seq| CoreEvent::SearchFailed {
            window_id: searching.window_id,
            request_seq,
            message: "disk I/O error".into(),
        };
        let (stale, latest) = (failure(1), failure(2));

        other.apply_core_event(latest.clone());
        assert!(other.notifications.is_empty());
        searching.apply_core_event(stale);
        assert!(searching.notifications.is_empty());
        searching.apply_core_event(latest);
        assert_eq!(searching.notifications.len(), 1);
        assert_eq!(searching.notifications[0].title, "Search Failed");
    }

    #[test]
    fn global_search_interleaved_windows_and_out_of_order_delivery() {
        let make_hit = |title: &str, snippet: &str| SearchHit {
            conversation_id: ConversationId::new(),
            conversation_title: title.to_owned(),
            message_id: MessageId::new(),
            snippet: snippet.to_owned(),
            role: Role::User,
            created_at: Utc::now(),
        };

        let hit_a1 = make_hit("Alpha Thread 1", "alpha first");
        let hit_b1 = make_hit("Beta Thread 1", "beta match");
        let hit_a2 = make_hit("Alpha Thread 2", "alpha second");

        // Delivery order #1: A2 arrives before A1, with B1 in between (A2 -> B1 -> A1).
        let mut win_a = ShaleUiState::default();
        let mut win_b = ShaleUiState::default();
        assert_ne!(win_a.window_id, win_b.window_id);

        let cmd_a1 = win_a.begin_global_search("alpha".into(), 50);
        let cmd_b1 = win_b.begin_global_search("beta".into(), 50);
        let cmd_a2 = win_a.begin_global_search("alpha2".into(), 50);

        let (a_id, a1_seq) = match cmd_a1 {
            AppCommand::SearchConversations {
                window_id,
                request_seq,
                query,
                ..
            } => {
                assert_eq!(query, "alpha");
                (window_id, request_seq)
            }
            other => panic!("expected SearchConversations, got {other:?}"),
        };
        let (b_id, b1_seq) = match cmd_b1 {
            AppCommand::SearchConversations {
                window_id,
                request_seq,
                query,
                ..
            } => {
                assert_eq!(query, "beta");
                (window_id, request_seq)
            }
            other => panic!("expected SearchConversations, got {other:?}"),
        };
        let (a2_id, a2_seq) = match cmd_a2 {
            AppCommand::SearchConversations {
                window_id,
                request_seq,
                query,
                ..
            } => {
                assert_eq!(query, "alpha2");
                (window_id, request_seq)
            }
            other => panic!("expected SearchConversations, got {other:?}"),
        };
        assert_eq!(a_id, win_a.window_id);
        assert_eq!(a2_id, win_a.window_id);
        assert_eq!(b_id, win_b.window_id);
        assert_eq!(a1_seq, 1);
        assert_eq!(b1_seq, 1);
        assert_eq!(a2_seq, 2);

        let ev_a1 = CoreEvent::SearchResults {
            window_id: a_id,
            request_seq: a1_seq,
            query: "alpha".into(),
            hits: vec![hit_a1.clone()],
            elapsed_ms: 5,
        };
        let ev_b1 = CoreEvent::SearchResults {
            window_id: b_id,
            request_seq: b1_seq,
            query: "beta".into(),
            hits: vec![hit_b1.clone()],
            elapsed_ms: 7,
        };
        let ev_a2 = CoreEvent::SearchResults {
            window_id: a_id,
            request_seq: a2_seq,
            query: "alpha2".into(),
            hits: vec![hit_a2.clone()],
            elapsed_ms: 12,
        };

        // Broadcast A2 -> B1 -> A1 to BOTH windows.
        for ev in [&ev_a2, &ev_b1, &ev_a1] {
            win_a.apply_core_event(ev.clone());
            win_b.apply_core_event(ev.clone());
        }

        assert_eq!(win_a.search_query, "alpha2");
        assert_eq!(win_a.search_hits, vec![hit_a2.clone()]);
        assert_eq!(win_a.search_elapsed_ms, 12);
        assert_eq!(win_a.last_applied_search_seq, 2);

        assert_eq!(win_b.search_query, "beta");
        assert_eq!(win_b.search_hits, vec![hit_b1.clone()]);
        assert_eq!(win_b.search_elapsed_ms, 7);
        assert_eq!(win_b.last_applied_search_seq, 1);

        // Delivery order #2: stale A1 arrives FIRST (before A2), then B1, then A2.
        // Neither window may ever accept A1 even before A2 arrives.
        let mut win_a = ShaleUiState::default();
        let mut win_b = ShaleUiState::default();
        let _ = win_a.begin_global_search("alpha".into(), 50);
        let _ = win_b.begin_global_search("beta".into(), 50);
        let _ = win_a.begin_global_search("alpha2".into(), 50);

        let ev_a1 = CoreEvent::SearchResults {
            window_id: win_a.window_id,
            request_seq: 1,
            query: "alpha".into(),
            hits: vec![hit_a1],
            elapsed_ms: 5,
        };
        let ev_b1 = CoreEvent::SearchResults {
            window_id: win_b.window_id,
            request_seq: 1,
            query: "beta".into(),
            hits: vec![hit_b1.clone()],
            elapsed_ms: 7,
        };
        let ev_a2 = CoreEvent::SearchResults {
            window_id: win_a.window_id,
            request_seq: 2,
            query: "alpha2".into(),
            hits: vec![hit_a2.clone()],
            elapsed_ms: 12,
        };

        // Deliver stale A1 first: both windows must ignore it.
        win_a.apply_core_event(ev_a1.clone());
        win_b.apply_core_event(ev_a1);
        assert_eq!(win_a.search_query, "alpha2");
        assert!(
            win_a.search_hits.is_empty(),
            "Window A must reject stale A1"
        );
        assert_eq!(win_b.search_query, "beta");
        assert!(
            win_b.search_hits.is_empty(),
            "Window B must reject Window A's A1"
        );

        // Deliver B1 next: only Window B accepts it.
        win_a.apply_core_event(ev_b1.clone());
        win_b.apply_core_event(ev_b1);
        assert_eq!(win_a.search_query, "alpha2");
        assert!(
            win_a.search_hits.is_empty(),
            "Window A must reject Window B's B1"
        );
        assert_eq!(win_b.search_query, "beta");
        assert_eq!(win_b.search_hits, vec![hit_b1.clone()]);

        // Deliver A2 last: only Window A accepts it.
        win_a.apply_core_event(ev_a2.clone());
        win_b.apply_core_event(ev_a2);
        assert_eq!(win_a.search_query, "alpha2");
        assert_eq!(win_a.search_hits, vec![hit_a2]);
        assert_eq!(win_b.search_query, "beta");
        assert_eq!(win_b.search_hits, vec![hit_b1]);
    }

    fn test_core_citation(tag: &str) -> shale_core::KnowledgeCitation {
        shale_core::KnowledgeCitation {
            citation_index: 1,
            folder_id: "docs".into(),
            folder_name: "docs".into(),
            relative_path: format!("notes/{tag}.md"),
            start_line: 10,
            end_line: 24,
            excerpt: format!("Retrieved RAG excerpt for {tag}."),
            score: 0.92,
            ..Default::default()
        }
    }

    #[test]
    fn saved_citations_show_without_an_event_and_after_eviction() {
        let (mut tree, msgs) = build_rag_tree("Reopened Thread", 1);
        let conversation_id = tree.conversation().id;
        tree.get_mut(msgs[0]).expect("reply").citations = vec![test_core_citation("alpha")];
        let reply = tree.get(msgs[0]).expect("reply").clone();
        let mut state = ShaleUiState {
            active_tree: Some(tree),
            ..ShaleUiState::default()
        };

        let shown = state.citations_for_message(&reply);
        assert_eq!(shown[0].location(), "notes/alpha.md:10-24");
        assert_eq!(shown[0].status_notice(), None);

        let mut changed = test_core_citation("alpha");
        changed.file_status = KnowledgeFileStatus::Changed;
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id,
            message_id: reply.id,
            citations: vec![changed],
        });
        assert_eq!(
            state.citations_for_message(&reply)[0].status_notice(),
            Some("File differs from the version used for this reply")
        );

        state.remove_message_citation(reply.id);
        assert_eq!(state.citations_for_message(&reply).len(), 1);
    }

    #[test]
    fn citations_keep_line_range_and_folder_name() {
        let (tree, msgs) = build_rag_tree("Cited Thread", 1);
        let conversation_id = tree.conversation().id;
        let mut state = ShaleUiState {
            active_tree: Some(tree),
            ..ShaleUiState::default()
        };
        let mut single_line = test_core_citation("beta");
        single_line.citation_index = 2;
        single_line.folder_name = "archive".into();
        single_line.end_line = single_line.start_line;
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id,
            message_id: msgs[0],
            citations: vec![test_core_citation("alpha"), single_line],
        });

        let shown: Vec<(String, &str)> = state.message_citations[&msgs[0]]
            .iter()
            .map(|c| (c.location(), c.folder_name.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("notes/alpha.md:10-24".to_owned(), "docs"),
                ("notes/beta.md:10".to_owned(), "archive"),
            ]
        );
    }

    fn build_rag_tree(title: &str, assistant_count: usize) -> (ConversationTree, Vec<MessageId>) {
        let conv = Conversation::new(title);
        let conv_id = conv.id;
        let mut messages = Vec::with_capacity(assistant_count * 2);
        let mut assistant_ids = Vec::with_capacity(assistant_count);
        let mut parent = None;
        for turn in 0..assistant_count {
            let user = Message::user(conv_id, parent, format!("Question {turn}"));
            let user_id = user.id;
            let assistant = Message::assistant(
                conv_id,
                Some(user_id),
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                format!("Grounded answer {turn} [1]."),
                MessageStatus::Complete,
            );
            let assistant_id = assistant.id;
            parent = Some(assistant_id);
            messages.push(user);
            messages.push(assistant);
            assistant_ids.push(assistant_id);
        }
        let tree = ConversationTree::from_messages(conv, messages).expect("tree");
        (tree, assistant_ids)
    }

    #[test]
    fn message_deleted_prunes_per_message_state_and_ignores_other_conversations() {
        let mut state = ShaleUiState::default();
        let (tree, answers) = build_rag_tree("Delete message", 2);
        let conv_id = tree.conversation().id;
        let [kept, removed] = answers[..] else {
            panic!("expected two answers");
        };
        let removed_prompt = tree.get(removed).and_then(|m| m.parent_id).expect("parent");
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });
        for id in [kept, removed] {
            state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: conv_id,
                message_id: id,
                citations: vec![test_core_citation("cite")],
            });
            state.expanded_reasoning.insert(id);
        }
        assert!(
            state
                .begin_message_edit(removed_prompt, "unsent draft")
                .is_some()
        );
        state.copied_message_id = Some(kept);

        let other = state.apply_core_event(CoreEvent::MessageDeleted {
            conversation_id: ConversationId::new(),
            message_id: removed_prompt,
            active_leaf: None,
        });
        assert_eq!(other.reset_scroller, None);
        assert_eq!(state.active_message_count(), 4);

        let effect = state.apply_core_event(CoreEvent::MessageDeleted {
            conversation_id: conv_id,
            message_id: removed_prompt,
            active_leaf: Some(kept),
        });
        assert_eq!(effect.reset_scroller, Some(2));
        assert_eq!(state.active_message_count(), 2);
        assert!(!state.message_citations.contains_key(&removed));
        assert!(state.message_citations.contains_key(&kept));
        assert_eq!(state.expanded_reasoning, HashSet::from([kept]));
        assert_eq!(state.editing_message_id, None);
        assert_eq!(
            effect.restore_composer_text.as_deref(),
            Some("unsent draft")
        );
        assert_eq!(state.copied_message_id, Some(kept));
    }

    #[test]
    fn deleted_text_leaves_global_search_in_every_window() {
        let conversation_id = ConversationId::new();
        let hit = |conversation_id, snippet: &str| SearchHit {
            conversation_id,
            conversation_title: snippet.to_owned(),
            message_id: MessageId::new(),
            snippet: snippet.to_owned(),
            role: Role::User,
            created_at: Utc::now(),
        };
        let other = hit(ConversationId::new(), "another key");
        let answer = |state: &ShaleUiState, hits: Vec<SearchHit>| CoreEvent::SearchResults {
            window_id: state.window_id,
            request_seq: state.search_request_seq,
            query: "key".into(),
            hits,
            elapsed_ms: 1,
        };
        // Neither the window's own chat nor its loaded tree matters.
        let message_id = MessageId::new();
        for event in [
            CoreEvent::MessageDeleted {
                conversation_id,
                message_id,
                active_leaf: None,
            },
            CoreEvent::ConversationDeleted { conversation_id },
        ] {
            let mut state = ShaleUiState::default();
            assert!(!state.apply_core_event(event.clone()).repeat_global_search);

            let _ = state.begin_global_search("key".into(), 50);
            // The answer on its way can still hold the deleted text, so it is replaced.
            let late = answer(&state, vec![hit(conversation_id, "sk-zebra key")]);
            assert!(state.apply_core_event(event.clone()).repeat_global_search);
            let _ = state.repeat_global_search(50);
            state.apply_core_event(late);
            assert!(state.search_hits.is_empty());

            let shown = vec![hit(conversation_id, "sk-zebra key"), other.clone()];
            let shown = answer(&state, shown);
            state.apply_core_event(shown);
            state.global_search_selected = 1;
            assert!(state.apply_core_event(event.clone()).repeat_global_search);
            assert_eq!(state.search_hits, std::slice::from_ref(&other));
            assert_eq!(state.global_search_selected, 0);

            // Nothing of this conversation is shown any more.
            assert!(!state.apply_core_event(event).repeat_global_search);

            // A window that missed events cannot know what is gone.
            assert!(state.forget_after_missed_events());
            assert!(state.search_hits.is_empty());
        }
    }

    #[test]
    fn commands_on_a_message_are_held_only_in_a_conversation_with_an_unanswered_deletion() {
        let mut state = ShaleUiState::default();
        let (tree, answers) = build_rag_tree("Hold sends", 1);
        let conversation_id = tree.conversation().id;
        let message_id = answers[0];
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });

        // A deletion elsewhere does not matter.
        state
            .deleting_messages
            .insert((ConversationId::new(), message_id));
        assert!(!state.hold_send_during_deletion());

        for answer in [
            CoreEvent::MessageDeleteFailed {
                conversation_id,
                message_id,
            },
            CoreEvent::MessageDeleted {
                conversation_id,
                message_id,
                active_leaf: None,
            },
            CoreEvent::ConversationDeleted { conversation_id },
        ] {
            // The announcement also reaches windows that did not ask for the deletion.
            state.apply_core_event(CoreEvent::MessageDeletePending {
                conversation_id,
                message_id,
            });
            assert!(state.hold_send_during_deletion());
            state.apply_core_event(answer);
            assert!(!state.hold_send_during_deletion());
            assert_eq!(state.deleting_messages.len(), 1);
        }

        // A window that missed the answer must not hold edits back forever.
        state
            .deleting_messages
            .insert((conversation_id, message_id));
        let _ = state.forget_after_missed_events();
        assert!(!state.hold_send_during_deletion());
    }

    #[test]
    fn message_citations_pruned_on_active_and_inactive_conversation_deletion() {
        let mut state = ShaleUiState::default();

        let (tree_a, msgs_a) = build_rag_tree("RAG Thread A", 2);
        let conv_a_id = tree_a.conversation().id;
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_a),
        });
        for (ix, &msg_id) in msgs_a.iter().enumerate() {
            state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: conv_a_id,
                message_id: msg_id,
                citations: vec![test_core_citation(&format!("a-{ix}"))],
            });
            state.expanded_sources.insert(msg_id);
        }

        let (tree_b, msgs_b) = build_rag_tree("RAG Thread B", 2);
        let conv_b_id = tree_b.conversation().id;
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_b),
        });
        for (ix, &msg_id) in msgs_b.iter().enumerate() {
            state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: conv_b_id,
                message_id: msg_id,
                citations: vec![test_core_citation(&format!("b-{ix}"))],
            });
            state.expanded_sources.insert(msg_id);
        }

        assert_eq!(state.message_citations.len(), 4);
        assert_eq!(state.message_citation_conversations.len(), 4);
        assert_eq!(state.message_citation_order.len(), 4);

        // Deleting inactive Conversation A prunes all of A's citations and expanded_sources
        // without disturbing active Conversation B.
        state.apply_core_event(CoreEvent::ConversationDeleted {
            conversation_id: conv_a_id,
        });
        for &msg_id in &msgs_a {
            assert!(!state.message_citations.contains_key(&msg_id));
            assert!(!state.message_citation_conversations.contains_key(&msg_id));
            assert!(!state.expanded_sources.contains(&msg_id));
        }
        for &msg_id in &msgs_b {
            assert!(state.message_citations.contains_key(&msg_id));
            assert!(state.expanded_sources.contains(&msg_id));
        }
        assert_eq!(state.message_citations.len(), 2);
        assert_eq!(state.message_citation_order.len(), 2);

        // Deleting active Conversation B prunes all remaining citations cleanly.
        state.apply_core_event(CoreEvent::ConversationDeleted {
            conversation_id: conv_b_id,
        });
        assert!(state.message_citations.is_empty());
        assert!(state.message_citation_conversations.is_empty());
        assert!(state.message_citation_order.is_empty());
        assert!(state.expanded_sources.is_empty());

        // Directly inserted active-tree citations (without tracking metadata) are also pruned
        // when the active conversation is deleted.
        let (tree_c, msgs_c) = build_rag_tree("Direct Fixture Thread", 1);
        let conv_c_id = tree_c.conversation().id;
        state.active_tree = Some(tree_c);
        state.message_citations.insert(
            msgs_c[0],
            vec![KnowledgeCitation {
                index: 1,
                folder_name: "docs".into(),
                path: "README.md".into(),
                start_line: 1,
                end_line: 1,
                excerpt: "Direct entry".into(),
                url: None,
                file_status: KnowledgeFileStatus::Unknown,
            }],
        );
        state.apply_core_event(CoreEvent::ConversationDeleted {
            conversation_id: conv_c_id,
        });
        assert!(state.message_citations.is_empty());
    }

    #[test]
    fn message_citations_bounded_across_many_rag_conversations_preserving_active() {
        let mut state = ShaleUiState::default();

        // Active conversation A has 5 RAG-grounded messages.
        let (tree_a, msgs_a) = build_rag_tree("Active RAG Thread", 5);
        let conv_a_id = tree_a.conversation().id;
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_a),
        });
        for (ix, &msg_id) in msgs_a.iter().enumerate() {
            state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: conv_a_id,
                message_id: msg_id,
                citations: vec![test_core_citation(&format!("active-{ix}"))],
            });
        }

        // Flood with citations from many background conversations while A remains active.
        let total_bg = MAX_CACHED_MESSAGE_CITATIONS + 64;
        let mut bg_msg_ids = Vec::with_capacity(total_bg);
        for ix in 0..total_bg {
            let bg_conv_id = ConversationId::new();
            let bg_msg_id = MessageId::new();
            bg_msg_ids.push(bg_msg_id);
            state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: bg_conv_id,
                message_id: bg_msg_id,
                citations: vec![test_core_citation(&format!("bg-{ix}"))],
            });
            assert!(
                state.message_citations.len() <= MAX_CACHED_MESSAGE_CITATIONS,
                "message_citations exceeded cap during background RAG flood: {}",
                state.message_citations.len()
            );
        }

        assert_eq!(state.message_citations.len(), MAX_CACHED_MESSAGE_CITATIONS);
        assert_eq!(
            state.message_citation_conversations.len(),
            MAX_CACHED_MESSAGE_CITATIONS
        );
        assert_eq!(
            state.message_citation_order.len(),
            MAX_CACHED_MESSAGE_CITATIONS
        );

        // Every citation belonging to the active conversation must remain intact.
        for &msg_id in &msgs_a {
            assert!(
                state.message_citations.contains_key(&msg_id),
                "active-conversation citation {msg_id} was evicted by background conversations"
            );
        }
        // Oldest background citations must have been evicted; most recent must remain.
        assert!(!state.message_citations.contains_key(&bg_msg_ids[0]));
        assert!(
            state
                .message_citations
                .contains_key(bg_msg_ids.last().expect("bg"))
        );

        // Now switch across many distinct RAG-grounded conversations sequentially.
        let switch_count = MAX_CACHED_MESSAGE_CITATIONS + 40;
        let mut last_active_msgs = Vec::new();
        for ix in 0..switch_count {
            let (tree, msgs) = build_rag_tree(&format!("Switched RAG {ix}"), 2);
            let conv_id = tree.conversation().id;
            state.apply_core_event(CoreEvent::ConversationLoaded {
                tree: Box::new(tree),
            });
            for (m_ix, &msg_id) in msgs.iter().enumerate() {
                state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
                    conversation_id: conv_id,
                    message_id: msg_id,
                    citations: vec![test_core_citation(&format!("sw-{ix}-{m_ix}"))],
                });
            }
            assert!(
                state.message_citations.len() <= MAX_CACHED_MESSAGE_CITATIONS,
                "message_citations exceeded cap after switch {ix}: {}",
                state.message_citations.len()
            );
            last_active_msgs = msgs;
        }

        assert_eq!(state.message_citations.len(), MAX_CACHED_MESSAGE_CITATIONS);
        assert_eq!(
            state.message_citation_conversations.len(),
            state.message_citations.len()
        );
        assert_eq!(
            state.message_citation_order.len(),
            state.message_citations.len()
        );
        for &msg_id in &last_active_msgs {
            assert!(
                state.message_citations.contains_key(&msg_id),
                "currently active conversation citation must remain immediately visible"
            );
        }
    }

    #[test]
    fn message_citations_revisit_refreshes_lru_and_caps_single_long_conversation() {
        let mut state = ShaleUiState::default();

        // Load Thread A and Thread B with one cited message each.
        let (tree_a, msgs_a) = build_rag_tree("Thread A", 1);
        let conv_a_id = tree_a.conversation().id;
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_a.clone()),
        });
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: conv_a_id,
            message_id: msgs_a[0],
            citations: vec![test_core_citation("thread-a")],
        });

        let (tree_b, msgs_b) = build_rag_tree("Thread B", 1);
        let conv_b_id = tree_b.conversation().id;
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_b),
        });
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: conv_b_id,
            message_id: msgs_b[0],
            citations: vec![test_core_citation("thread-b")],
        });

        // Revisit Thread A so its citation becomes more recent than Thread B's.
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_a),
        });

        // Switch through MAX_CACHED_MESSAGE_CITATIONS - 1 new threads (forcing 1 eviction).
        for ix in 0..(MAX_CACHED_MESSAGE_CITATIONS - 1) {
            let (tree, msgs) = build_rag_tree(&format!("Filler {ix}"), 1);
            let conv_id = tree.conversation().id;
            state.apply_core_event(CoreEvent::ConversationLoaded {
                tree: Box::new(tree),
            });
            state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: conv_id,
                message_id: msgs[0],
                citations: vec![test_core_citation(&format!("filler-{ix}"))],
            });
        }

        assert_eq!(state.message_citations.len(), MAX_CACHED_MESSAGE_CITATIONS);
        assert!(
            !state.message_citations.contains_key(&msgs_b[0]),
            "least-recently-visited Thread B citation should be evicted first"
        );
        assert!(
            state.message_citations.contains_key(&msgs_a[0]),
            "recently-revisited Thread A citation should survive the first eviction"
        );

        // Updating an existing message's citations must replace in place without duplicating
        // entries, and an empty citation update removes the entry cleanly.
        let (long_tree, long_msgs) =
            build_rag_tree("Single Long RAG Thread", MAX_CACHED_MESSAGE_CITATIONS + 20);
        let long_conv_id = long_tree.conversation().id;
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(long_tree),
        });
        for (ix, &msg_id) in long_msgs.iter().enumerate() {
            state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: long_conv_id,
                message_id: msg_id,
                citations: vec![test_core_citation(&format!("long-{ix}"))],
            });
            assert!(state.message_citations.len() <= MAX_CACHED_MESSAGE_CITATIONS);
        }

        assert_eq!(state.message_citations.len(), MAX_CACHED_MESSAGE_CITATIONS);
        assert_eq!(
            state.message_citation_order.len(),
            MAX_CACHED_MESSAGE_CITATIONS
        );
        // Oldest 20 messages from the single over-cap conversation were evicted; newest survive.
        for &old_id in &long_msgs[..20] {
            assert!(!state.message_citations.contains_key(&old_id));
        }
        for &recent_id in &long_msgs[20..] {
            assert!(state.message_citations.contains_key(&recent_id));
        }

        let last_id = *long_msgs.last().expect("last msg");
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: long_conv_id,
            message_id: last_id,
            citations: vec![test_core_citation("updated-last")],
        });
        assert_eq!(state.message_citations.len(), MAX_CACHED_MESSAGE_CITATIONS);
        assert_eq!(
            state.message_citation_order.len(),
            MAX_CACHED_MESSAGE_CITATIONS
        );
        assert_eq!(
            state.message_citations[&last_id][0].path,
            "notes/updated-last.md"
        );

        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: long_conv_id,
            message_id: last_id,
            citations: Vec::new(),
        });
        assert!(!state.message_citations.contains_key(&last_id));
        assert!(!state.message_citation_conversations.contains_key(&last_id));
        assert_eq!(
            state.message_citations.len(),
            MAX_CACHED_MESSAGE_CITATIONS - 1
        );
        assert_eq!(
            state.message_citation_order.len(),
            MAX_CACHED_MESSAGE_CITATIONS - 1
        );
    }

    #[test]
    fn message_citations_active_eviction_invalidates_both_incoming_and_evicted_rows() {
        let mut state = ShaleUiState::default();

        // Single active conversation with MAX_CACHED_MESSAGE_CITATIONS + 1 assistant turns,
        // plus one sibling branch message on the last turn to test off-branch arrivals.
        let (mut tree, msgs) =
            build_rag_tree("Active Eviction Effects", MAX_CACHED_MESSAGE_CITATIONS + 1);
        let conv_id = tree.conversation().id;
        let last_active_id = *msgs.last().expect("257th assistant msg");
        let last_parent = tree.get(last_active_id).and_then(|m| m.parent_id);
        let off_branch_msg = Message::assistant(
            conv_id,
            last_parent,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Sibling branch answer [1].",
            MessageStatus::Complete,
        );
        let off_branch_id = off_branch_msg.id;
        tree.insert_message(off_branch_msg)
            .expect("insert off-branch assistant");
        tree.conversation_mut().active_leaf = Some(last_active_id);

        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });

        // Fill the cache with 1 inactive citation and MAX_CACHED_MESSAGE_CITATIONS - 1 active
        // citations, then add the 256th active citation: inactive eviction must only remeasure
        // the incoming active row.
        let bg_conv_id = ConversationId::new();
        let bg_msg_id = MessageId::new();
        let bg_effect = state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: bg_conv_id,
            message_id: bg_msg_id,
            citations: vec![test_core_citation("inactive-bg")],
        });
        assert!(bg_effect.remeasure_rows().is_empty());

        for (ix, &msg_id) in msgs[..MAX_CACHED_MESSAGE_CITATIONS].iter().enumerate() {
            let expected_row = state.active_row_index(msg_id).expect("active row");
            let eff = state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: conv_id,
                message_id: msg_id,
                citations: vec![test_core_citation(&format!("active-{ix}"))],
            });
            assert_eq!(eff.remeasure_row, Some(expected_row));
            assert!(
                eff.extra_remeasure_rows.is_empty(),
                "inactive eviction should not invalidate any second active row"
            );
            assert_eq!(eff.remeasure_rows(), vec![expected_row]);
        }
        assert!(!state.message_citations.contains_key(&bg_msg_id));
        assert_eq!(state.message_citations.len(), MAX_CACHED_MESSAGE_CITATIONS);

        // Expand Sources on the oldest cited active message, then load citations for the 257th.
        let oldest_id = msgs[0];
        let oldest_row = state.active_row_index(oldest_id).expect("oldest row");
        let incoming_row = state
            .active_row_index(last_active_id)
            .expect("incoming 257th row");
        state.expanded_sources.insert(oldest_id);

        let eviction_effect = state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: conv_id,
            message_id: last_active_id,
            citations: vec![test_core_citation("active-256")],
        });

        assert!(!state.message_citations.contains_key(&oldest_id));
        assert!(
            !state
                .message_citation_conversations
                .contains_key(&oldest_id)
        );
        assert!(
            !state.expanded_sources.contains(&oldest_id),
            "evicted message must also be removed from expanded_sources"
        );
        assert!(state.message_citations.contains_key(&last_active_id));
        assert_eq!(eviction_effect.remeasure_row, Some(incoming_row));
        assert_eq!(eviction_effect.extra_remeasure_rows, vec![oldest_row]);
        assert_eq!(
            eviction_effect.remeasure_rows(),
            vec![incoming_row, oldest_row]
        );

        // Loading citations for an off-branch message of the active conversation evicts the next
        // oldest active-branch citation (`msgs[1]`) and must still request remeasurement for it.
        let second_oldest_id = msgs[1];
        let second_oldest_row = state
            .active_row_index(second_oldest_id)
            .expect("second oldest row");
        assert!(state.active_row_index(off_branch_id).is_none());
        let off_branch_effect = state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: conv_id,
            message_id: off_branch_id,
            citations: vec![test_core_citation("off-branch")],
        });
        assert!(!state.message_citations.contains_key(&second_oldest_id));
        assert_eq!(off_branch_effect.remeasure_row, Some(second_oldest_row));
        assert!(off_branch_effect.extra_remeasure_rows.is_empty());
        assert_eq!(off_branch_effect.remeasure_rows(), vec![second_oldest_row]);
    }

    #[test]
    fn url_fetch_results_apply_only_to_the_requesting_window() {
        let url = "https://example.com/docs".to_owned();
        let mut requester = ShaleUiState::default();
        let mut other = ShaleUiState::default();
        assert_ne!(requester.window_id, other.window_id);
        // Both windows wait for the same URL, so matching on the URL alone is not enough.
        requester.pending_url_fetches.push(url.clone());
        other.pending_url_fetches.push(url.clone());

        let failed = CoreEvent::ContextAttachmentFailed {
            window_id: requester.window_id,
            label: url.clone(),
            error: "blocked address".into(),
            source_url: Some(url.clone()),
        };
        let _ = requester.apply_core_event(failed.clone());
        let _ = other.apply_core_event(failed);
        assert!(requester.pending_url_fetches.is_empty());
        assert_eq!(requester.notifications.len(), 1);
        assert_eq!(requester.notifications[0].title, "URL Context Error");
        assert_eq!(requester.notifications[0].message, "blocked address");
        assert_eq!(other.pending_url_fetches, vec![url.clone()]);
        assert!(other.notifications.is_empty());

        requester.pending_url_fetches.push(url.clone());
        let ready = CoreEvent::ContextAttachmentReady {
            target: None,
            window_id: requester.window_id,
            attachment: Attachment {
                id: AttachmentId::new(),
                name: "docs".into(),
                mime_type: "text/plain".into(),
                kind: AttachmentKind::TextSnippet,
                size_bytes: 4,
                path: Some(url.clone()),
                data_base64: Some("ZG9jcw==".into()),
            },
            source_url: Some(url.clone()),
        };
        let _ = requester.apply_core_event(ready.clone());
        let _ = other.apply_core_event(ready);
        assert!(requester.pending_url_fetches.is_empty());
        assert_eq!(requester.composer_attachments.len(), 1);
        assert_eq!(other.pending_url_fetches, vec![url]);
        assert!(other.composer_attachments.is_empty());
    }

    #[test]
    fn switching_conversations_prunes_per_conversation_caches_and_disclosure_state() {
        let mut state = ShaleUiState::default();

        let conv_a = Conversation::new("Chat A");
        let cid_a = conv_a.id;
        let mut tree_a = ConversationTree::new(conv_a);
        let u_a = Message::user(cid_a, None, "Question A");
        let u_a_id = u_a.id;
        tree_a.insert_message(u_a).unwrap();
        let a_a = Message::assistant(
            cid_a,
            Some(u_a_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Answer A",
            MessageStatus::Complete,
        );
        let a_a_id = a_a.id;
        tree_a.insert_message(a_a).unwrap();

        let eff_a = state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_a),
        });
        assert!(eff_a.conversation_changed);

        // Populate per-conversation caches and disclosure sets on Chat A.
        let _ = state.message_content_shared(a_a_id, "Answer A");
        let (branch_nodes, _) = state.cached_branch_map();
        assert_eq!(branch_nodes.len(), 2);
        state.expanded_reasoning.insert(a_a_id);
        state.expanded_tool_outputs.insert(ToolCallId::new());
        state.expanded_tool_args.insert(ToolCallId::new());
        assert!(!state.message_text_cache.borrow().entries.is_empty());
        assert!(!state.branch_map_cache.borrow().rows.is_empty());

        // Switching to Chat B clears Chat A's disclosure state, branch_map_cache, and message_text_cache.
        let conv_b = Conversation::new("Chat B");
        let cid_b = conv_b.id;
        let mut tree_b = ConversationTree::new(conv_b);
        let u_b = Message::user(cid_b, None, "Question B");
        tree_b.insert_message(u_b).unwrap();

        let eff_b = state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree_b),
        });
        assert!(eff_b.conversation_changed);
        assert_eq!(eff_b.reset_scroller, Some(1));
        assert!(state.expanded_reasoning.is_empty());
        assert!(state.expanded_tool_outputs.is_empty());
        assert!(state.expanded_tool_args.is_empty());
        assert!(state.message_text_cache.borrow().entries.is_empty());
        assert!(
            state.branch_map_cache.borrow().rows.is_empty(),
            "switching conversations must drop old branch_map_cache nodes immediately"
        );
    }

    #[test]
    fn message_timestamp_converts_fractional_hour_and_midnight_offsets() {
        let ist = FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("UTC+05:30");
        let npt = FixedOffset::east_opt(5 * 3600 + 45 * 60).expect("UTC+05:45");
        let nst = FixedOffset::west_opt(3 * 3600 + 30 * 60).expect("UTC-03:30");
        let pst = FixedOffset::west_opt(8 * 3600).expect("UTC-08:00");
        let utc_zero = FixedOffset::east_opt(0).expect("UTC+00:00");

        // Exact issue #363 scenario: 17:46 UTC in Asia/Kolkata (+05:30) displays 23:16.
        let ts_evening = Utc.with_ymd_and_hms(2026, 12, 19, 17, 46, 0).unwrap();
        assert_eq!(format_message_timestamp_in(ts_evening, &ist), "23:16");
        assert_eq!(format_message_timestamp_in(ts_evening, &utc_zero), "17:46");

        // Forward midnight rollover across a fractional-hour offset (+05:30 and +05:45).
        let ts_late_utc = Utc.with_ymd_and_hms(2026, 12, 19, 20, 45, 0).unwrap();
        assert_eq!(format_message_timestamp_in(ts_late_utc, &ist), "02:15");
        let ts_midnight_boundary = Utc.with_ymd_and_hms(2026, 12, 19, 18, 30, 0).unwrap();
        assert_eq!(
            format_message_timestamp_in(ts_midnight_boundary, &ist),
            "00:00"
        );
        assert_eq!(
            format_message_timestamp_in(ts_midnight_boundary, &npt),
            "00:15"
        );

        // Backward midnight rollover across negative fractional and whole-hour offsets.
        let ts_early_utc = Utc.with_ymd_and_hms(2026, 12, 19, 2, 15, 0).unwrap();
        assert_eq!(format_message_timestamp_in(ts_early_utc, &nst), "22:45");
        let ts_early_pst = Utc.with_ymd_and_hms(2026, 12, 19, 3, 5, 0).unwrap();
        assert_eq!(format_message_timestamp_in(ts_early_pst, &pst), "19:05");

        // Local helper matches chrono::Local directly.
        assert_eq!(
            format_message_timestamp_local(ts_evening),
            ts_evening.with_timezone(&Local).format("%H:%M").to_string()
        );

        // ShaleUiState honors explicit timestamp_offset and falls back to Local without
        // altering the stored UTC timestamp on Message.
        let mut msg = Message::user(ConversationId::new(), None, "Check timestamp");
        msg.created_at = ts_evening;

        let mut state = ShaleUiState::default();
        assert_eq!(
            state.format_message_timestamp(msg.created_at),
            format_message_timestamp_local(ts_evening)
        );
        state.timestamp_offset = Some(ist);
        assert_eq!(state.format_message_timestamp(msg.created_at), "23:16");

        // {{date}} is the user's calendar day: 19:30 UTC is already the next day in India.
        let late_utc = Utc.with_ymd_and_hms(2026, 12, 19, 19, 30, 0).unwrap();
        assert_eq!(state.format_prompt_date(late_utc), "2026-12-20");
        assert_eq!(msg.created_at, ts_evening);
    }

    /// Time zone with clock changes, given as `(UTC instant, new offset in hours)`.
    #[derive(Debug, Clone)]
    struct ZoneWithTransitions {
        initial_hours: i32,
        transitions: Vec<(chrono::NaiveDateTime, i32)>,
    }

    #[derive(Debug, Clone)]
    struct OffsetInZone {
        zone: ZoneWithTransitions,
        fixed: FixedOffset,
    }

    impl chrono::Offset for OffsetInZone {
        fn fix(&self) -> FixedOffset {
            self.fixed
        }
    }

    impl std::fmt::Display for OffsetInZone {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            std::fmt::Display::fmt(&self.fixed, f)
        }
    }

    impl TimeZone for ZoneWithTransitions {
        type Offset = OffsetInZone;

        fn from_offset(offset: &OffsetInZone) -> Self {
            offset.zone.clone()
        }

        fn offset_from_local_date(
            &self,
            local: &NaiveDate,
        ) -> chrono::MappedLocalTime<OffsetInZone> {
            self.offset_from_local_datetime(&local.and_time(NaiveTime::MIN))
        }

        fn offset_from_local_datetime(
            &self,
            local: &chrono::NaiveDateTime,
        ) -> chrono::MappedLocalTime<OffsetInZone> {
            let mut hours: Vec<i32> = self.transitions.iter().map(|(_, h)| *h).collect();
            hours.push(self.initial_hours);
            // The larger offset is the earlier instant.
            hours.sort_unstable_by(|a, b| b.cmp(a));
            hours.dedup();
            let valid: Vec<OffsetInZone> = hours
                .into_iter()
                .filter_map(|h| {
                    let offset =
                        self.offset_from_utc_datetime(&(*local - Duration::hours(h.into())));
                    (offset.fixed.local_minus_utc() == h * 3600).then_some(offset)
                })
                .collect();
            match valid.as_slice() {
                [] => chrono::MappedLocalTime::None,
                [only] => chrono::MappedLocalTime::Single(only.clone()),
                [first, .., last] => {
                    chrono::MappedLocalTime::Ambiguous(first.clone(), last.clone())
                }
            }
        }

        fn offset_from_utc_date(&self, utc: &NaiveDate) -> OffsetInZone {
            self.offset_from_utc_datetime(&utc.and_time(NaiveTime::MIN))
        }

        fn offset_from_utc_datetime(&self, utc: &chrono::NaiveDateTime) -> OffsetInZone {
            let hours = self
                .transitions
                .iter()
                .rev()
                .find(|(at, _)| at <= utc)
                .map_or(self.initial_hours, |(_, hours)| *hours);
            OffsetInZone {
                zone: self.clone(),
                fixed: FixedOffset::east_opt(hours * 3600).expect("valid offset"),
            }
        }
    }

    fn utc(text: &str) -> DateTime<Utc> {
        text.parse().expect("valid UTC timestamp")
    }

    /// Central European Time in 2026: 29 March has 23 hours and 25 October has 25.
    fn central_europe_2026() -> ZoneWithTransitions {
        ZoneWithTransitions {
            initial_hours: 1,
            transitions: vec![
                (utc("2026-03-29T01:00:00Z").naive_utc(), 2),
                (utc("2026-10-25T01:00:00Z").naive_utc(), 1),
            ],
        }
    }

    fn sidebar_summary(title: &str, updated_at: DateTime<Utc>) -> ConversationSummary {
        ConversationSummary {
            id: ConversationId::new(),
            title: title.into(),
            folder_id: None,
            pinned: false,
            preset_id: None,
            created_at: updated_at,
            updated_at,
            message_count: 1,
            preview: None,
        }
    }

    /// Heading above each conversation when the sidebar is built at `now`.
    fn sidebar_sections_at<Tz: TimeZone>(
        state: &ShaleUiState,
        now: &DateTime<Tz>,
    ) -> Vec<(String, String)> {
        state.ensure_sidebar_cache_at(now);
        let mut heading = String::new();
        let mut sections = Vec::new();
        for row in state.sidebar_cache.borrow().rows.iter() {
            match row {
                SidebarDisplayRow::SectionHeader(section) => heading = section.label(),
                SidebarDisplayRow::Conversation {
                    conversation_index, ..
                } => sections.push((
                    heading.clone(),
                    state.conversations[*conversation_index].title.clone(),
                )),
                _ => {}
            }
        }
        sections
    }

    fn assert_sections(actual: &[(String, String)], expected: &[(&str, &str)]) {
        let actual: Vec<(&str, &str)> = actual
            .iter()
            .map(|(section, title)| (section.as_str(), title.as_str()))
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn sidebar_groups_by_local_calendar_day() {
        let kolkata = FixedOffset::east_opt(5 * 3600 + 1800).expect("valid offset");
        let local = |day: u32, month: u32, hour: u32, minute: u32| {
            kolkata
                .with_ymd_and_hms(2026, month, day, hour, minute, 0)
                .unwrap()
                .with_timezone(&Utc)
        };
        // Monday 21 December 2026, 09:00.
        let now = local(21, 12, 9, 0).with_timezone(&kolkata);
        let state = ShaleUiState {
            conversations: vec![
                sidebar_summary("clock was ahead", local(22, 12, 10, 0)),
                sidebar_summary("this morning", local(21, 12, 0, 5)),
                sidebar_summary("23:30 last night", local(20, 12, 23, 30)),
                sidebar_summary("Saturday", local(19, 12, 9, 30)),
                sidebar_summary("7 days ago", local(14, 12, 0, 0)),
                sidebar_summary("8 days ago", local(13, 12, 23, 59)),
                sidebar_summary("30 days ago", local(21, 11, 0, 0)),
                sidebar_summary("31 days ago", local(20, 11, 23, 59)),
                sidebar_summary("early November", local(1, 11, 0, 0)),
                sidebar_summary("end of October", local(31, 10, 23, 59)),
            ],
            ..ShaleUiState::default()
        };
        assert_sections(
            &sidebar_sections_at(&state, &now),
            &[
                ("TODAY", "clock was ahead"),
                ("TODAY", "this morning"),
                ("YESTERDAY", "23:30 last night"),
                ("PREVIOUS 7 DAYS", "Saturday"),
                ("PREVIOUS 7 DAYS", "7 days ago"),
                ("PREVIOUS 30 DAYS", "8 days ago"),
                ("PREVIOUS 30 DAYS", "30 days ago"),
                ("NOVEMBER 2026", "31 days ago"),
                ("NOVEMBER 2026", "early November"),
                ("OCTOBER 2026", "end of October"),
            ],
        );
    }

    #[test]
    fn sidebar_days_follow_clock_changes() {
        let zone = central_europe_2026();
        // 00:30 after the 23-hour day: 23 h 45 min ago was already the day before yesterday.
        let state = ShaleUiState {
            conversations: vec![
                sidebar_summary("29 March 00:10", utc("2026-03-28T23:10:00Z")),
                sidebar_summary("28 March 23:45", utc("2026-03-28T22:45:00Z")),
            ],
            ..ShaleUiState::default()
        };
        assert_sections(
            &sidebar_sections_at(&state, &utc("2026-03-29T22:30:00Z").with_timezone(&zone)),
            &[
                ("YESTERDAY", "29 March 00:10"),
                ("PREVIOUS 7 DAYS", "28 March 23:45"),
            ],
        );
        // 23:50 on the 25-hour day: 24 h 45 min ago is still today.
        let state = ShaleUiState {
            conversations: vec![
                sidebar_summary("25 October 00:05", utc("2026-10-24T22:05:00Z")),
                sidebar_summary("24 October 23:55", utc("2026-10-24T21:55:00Z")),
            ],
            ..ShaleUiState::default()
        };
        assert_sections(
            &sidebar_sections_at(&state, &utc("2026-10-25T22:50:00Z").with_timezone(&zone)),
            &[
                ("TODAY", "25 October 00:05"),
                ("YESTERDAY", "24 October 23:55"),
            ],
        );
    }

    #[test]
    fn next_local_day_start_handles_short_long_and_missing_midnights() {
        let zone = central_europe_2026();
        let next = |now: &str| next_local_day_start(&utc(now).with_timezone(&zone));
        assert_eq!(next("2026-03-28T23:00:00Z"), utc("2026-03-29T22:00:00Z"));
        assert_eq!(next("2026-10-24T22:00:00Z"), utc("2026-10-25T23:00:00Z"));
        assert_eq!(next("2026-12-21T22:59:59Z"), utc("2026-12-21T23:00:00Z"));

        // Clocks go from 00:00 to 01:00, so the day starts at 01:00.
        let skips_midnight = ZoneWithTransitions {
            initial_hours: 2,
            transitions: vec![(utc("2026-04-23T22:00:00Z").naive_utc(), 3)],
        };
        assert_eq!(
            next_local_day_start(&utc("2026-04-23T12:00:00Z").with_timezone(&skips_midnight)),
            utc("2026-04-23T22:00:00Z")
        );
    }

    #[test]
    fn cached_sidebar_regroups_at_midnight_and_after_a_time_zone_change() {
        let state = ShaleUiState {
            conversations: vec![sidebar_summary("chat", utc("2026-12-21T20:00:00Z"))],
            ..ShaleUiState::default()
        };
        let evening = utc("2026-12-21T23:00:00Z");
        assert_sections(&sidebar_sections_at(&state, &evening), &[("TODAY", "chat")]);
        let before_midnight = utc("2026-12-21T23:59:59Z");
        sidebar_sections_at(&state, &before_midnight);
        assert_eq!(state.sidebar_cache_rebuilds(), 1, "same day, same groups");

        let midnight = utc("2026-12-22T00:00:00Z");
        assert_sections(
            &sidebar_sections_at(&state, &midnight),
            &[("YESTERDAY", "chat")],
        );
        assert_eq!(state.sidebar_cache_rebuilds(), 2);

        // Five hours further east the chat is from 22 December, and so is `midnight`.
        let east = FixedOffset::east_opt(5 * 3600).expect("valid offset");
        assert_sections(
            &sidebar_sections_at(&state, &midnight.with_timezone(&east)),
            &[("TODAY", "chat")],
        );
    }

    #[test]
    fn sidebar_search_opens_folders_with_matches_and_leaves_out_the_others() {
        let work = Folder::new("Work", 0);
        let empty = Folder::new("Empty", 1);
        let mut inside = sidebar_summary("needle chat", Utc::now());
        inside.folder_id = Some(work.id);
        let inside_id = inside.id;
        let mut state = ShaleUiState {
            conversations: vec![inside, sidebar_summary("other", Utc::now())],
            collapsed_folders: HashSet::from([work.id]),
            folders: vec![work.clone(), empty],
            ..ShaleUiState::default()
        };
        assert!(
            !state
                .visible_sidebar_conversation_ids()
                .contains(&inside_id)
        );

        state.set_sidebar_search_query("needle".into());
        assert_eq!(state.visible_sidebar_conversation_ids(), vec![inside_id]);
        let listed: Vec<(FolderId, usize, bool)> = state
            .sidebar_display_rows()
            .iter()
            .filter_map(|row| match row {
                SidebarDisplayRow::Folder {
                    folder_id,
                    item_count,
                    collapsed,
                    ..
                } => Some((*folder_id, *item_count, *collapsed)),
                _ => None,
            })
            .collect();
        assert_eq!(listed, vec![(work.id, 1, false)]);
        state.move_sidebar_focus(true);
        assert_eq!(
            state.sidebar_focus,
            Some(SidebarFocusTarget::Conversation(inside_id))
        );

        // A click on the folder during the search must not change it for later.
        state.toggle_sidebar_folder(work.id);
        state.set_sidebar_search_query("nothing like this".into());
        assert_eq!(state.sidebar_focus, None);
        assert!(state.sidebar_display_rows().is_empty());

        state.set_sidebar_search_query(String::new());
        assert_eq!(state.collapsed_folders, HashSet::from([work.id]));
        assert!(
            !state
                .visible_sidebar_conversation_ids()
                .contains(&inside_id)
        );
    }

    #[test]
    fn sidebar_focus_stays_on_its_conversation_when_the_list_changes() {
        let now = Utc::now();
        let mut state = ShaleUiState::default();
        state.apply_core_event(CoreEvent::ConversationsLoaded {
            conversations: (0..5)
                .map(|i| sidebar_summary(&format!("chat {i}"), now - Duration::seconds(i)))
                .collect(),
            folders: Vec::new(),
        });
        let ids = state.visible_sidebar_conversation_ids();
        let focus = |ix: usize| Some(SidebarFocusTarget::Conversation(ids[ix]));
        for _ in 0..3 {
            state.move_sidebar_focus(true);
        }
        assert_eq!(state.sidebar_focus, focus(2));

        let mut summary = state.conversations[4].clone();
        summary.updated_at = now + Duration::seconds(1);
        state.apply_core_event(CoreEvent::ConversationSummaryUpdated { summary });
        assert_eq!(state.visible_sidebar_conversation_ids()[0], ids[4]);
        assert_eq!(state.visible_sidebar_focus(), focus(2));

        // Order is now 4, 0, 1, 2, 3. A deleted row is not replaced by its neighbor, but the
        // arrow keys go on from its place.
        state.move_sidebar_focus(false);
        assert_eq!(state.sidebar_focus, focus(1));
        state.apply_core_event(CoreEvent::ConversationDeleted {
            conversation_id: ids[1],
        });
        assert_eq!(state.visible_sidebar_focus(), None);
        let mut backward = state.clone();
        state.move_sidebar_focus(true);
        assert_eq!(state.sidebar_focus, focus(2));
        backward.move_sidebar_focus(false);
        assert_eq!(backward.sidebar_focus, focus(0));
    }

    #[test]
    fn left_and_right_walk_sidebar_folders_like_a_tree() {
        let folder = Folder::new("Work", 0);
        let mut child = sidebar_summary("child", Utc::now());
        child.folder_id = Some(folder.id);
        let child_target = SidebarFocusTarget::Conversation(child.id);
        let folder_target = SidebarFocusTarget::Folder(folder.id);
        let mut state = ShaleUiState {
            conversations: vec![child],
            folders: vec![folder.clone()],
            ..ShaleUiState::default()
        };
        state.move_sidebar_focus(true);
        assert_eq!(state.sidebar_focus, Some(folder_target));
        assert!(state.step_sidebar_tree(true));
        assert_eq!(state.sidebar_focus, Some(child_target));
        assert!(!state.step_sidebar_tree(true));
        assert!(state.step_sidebar_tree(false));
        assert_eq!(state.sidebar_focus, Some(folder_target));
        assert!(state.step_sidebar_tree(false));
        assert!(state.collapsed_folders.contains(&folder.id));
        assert!(!state.step_sidebar_tree(false));
        assert!(state.step_sidebar_tree(true));
        assert!(state.collapsed_folders.is_empty());
    }
}
