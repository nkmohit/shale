//! Bidirectional command and event protocol decoupling `shale-ui` from I/O engines.
//!
//! The UI sends [`AppCommand`] messages to the background engine and renders state
//! updates driven exclusively by incoming [`CoreEvent`] notifications.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::analytics::{CostPeriod, CostSummary, SearchHit};
use crate::arena::ArenaSession;
use crate::context_budget::SpendScope;
use crate::ids::{
    ArenaSessionId, ConversationId, FolderId, MessageId, PresetId, ProviderId, ToolCallId, WindowId,
};
use crate::mcp::{
    McpServerConfig, McpServerStatus, McpToolSpec, ToolCallRecord, parse_scoped_tool_key,
};
use crate::preset::AssistantPreset;
use crate::prompts::{PromptImportMode, PromptTemplate};
use crate::provider::{
    DEFAULT_MODEL_ID, ModelInfo, ModelParams, ProviderConfig, ProviderKind, ResponseLatency,
    SecretKey, TokenUsage,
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

/// Default portable accelerator for toggling the system-wide Quick Ask overlay.
pub const DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT: &str = "CmdOrCtrl+Shift+Space";

/// Default seconds to wait for a model server to send response headers.
///
/// Local servers can take minutes to load a model or process a long prompt
/// before they answer, so this is far longer than a cloud provider needs.
pub const DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS: u32 = 300;
/// Smallest accepted [`AppPreferences::response_header_timeout_secs`].
pub const MIN_RESPONSE_HEADER_TIMEOUT_SECS: u32 = 30;
/// Largest accepted [`AppPreferences::response_header_timeout_secs`].
pub const MAX_RESPONSE_HEADER_TIMEOUT_SECS: u32 = 3600;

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

/// Smart auto-titling strategy for new conversations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoTitleMode {
    /// Never overwrite default titles automatically.
    Off,
    /// Immediate deterministic heuristic title + non-blocking refinement via active model.
    #[default]
    ActiveModel,
    /// Immediate deterministic heuristic title + fast/cheap utility model refinement.
    FastModel,
}

impl AutoTitleMode {
    /// Human-readable display label for settings pickers.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::ActiveModel => "Active model",
            Self::FastModel => "Fast utility model",
        }
    }
}

/// Optional configuration for semantic neural embeddings via an Ollama or
/// OpenAI-compatible `/v1/embeddings` endpoint.
///
/// When disabled, unconfigured, or unreachable at index/query time, Shale
/// automatically falls back to its built-in zero-dependency lexical BM25 +
/// 256-dim feature-hashed vector retrieval.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeEmbeddingConfig {
    /// Whether to use an external/local `/v1/embeddings` endpoint for semantic retrieval.
    pub enabled: bool,
    /// Base URL of an Ollama or OpenAI-compatible server (e.g.
    /// `http://127.0.0.1:11434/v1` or `https://api.openai.com/v1`). `/v1` is
    /// added when only the server root is given.
    pub endpoint_url: String,
    /// Embedding model identifier (e.g. `nomic-embed-text`, `text-embedding-3-small`).
    pub model: String,
}

impl KnowledgeEmbeddingConfig {
    /// Returns `true` when semantic embeddings are enabled with both a non-empty
    /// endpoint URL and model identifier.
    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.enabled && !self.endpoint_url.trim().is_empty() && !self.model.trim().is_empty()
    }

    /// Trims whitespace and strips ASCII control characters from configured fields.
    pub fn sanitize(&mut self) {
        self.endpoint_url = self
            .endpoint_url
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        self.model = self
            .model
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
    }
}

/// Versioned user preferences persisted across restarts under `ui.preferences.v1`.
///
/// Missing and unknown *fields* are tolerated by serde, but one unrecognized *value*
/// (such as a provider kind written by a newer build) fails a plain deserialize of the
/// whole struct. Read the stored blob with [`Self::decode_stored`], which keeps every
/// field that is still readable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppPreferences {
    pub send_mode: SendMode,
    pub active_theme_name: String,
    pub is_dark: bool,
    pub ui_font_scale: f32,
    pub prose_size_px: f32,
    pub code_size_px: f32,
    pub line_height: f32,
    pub compact_density: bool,
    pub show_perf_chip: bool,
    pub sidebar_collapsed: bool,
    pub inspector_collapsed: bool,
    pub reduced_motion: bool,
    pub always_visible_focus_rings: bool,
    pub monthly_budget_usd: f64,
    /// Monthly spend warning threshold percentage (`1.0..=100.0`, default `80.0`).
    pub budget_warning_pct: f64,
    /// When `true`, ask for explicit confirmation before sending when monthly spend >= 100% of budget.
    pub confirm_over_budget_send: bool,
    /// Smart conversation auto-titling mode.
    pub auto_title_mode: AutoTitleMode,
    pub knowledge_rag_enabled: bool,
    /// Canonical portable accelerator string for the global Quick Ask shortcut
    /// (e.g. `"CmdOrCtrl+Shift+Space"` or `"Alt+Space"`).
    pub global_quick_ask_shortcut: String,
    /// Whether closing the main window keeps Shale resident in the system tray / menu bar.
    pub keep_in_tray: bool,
    /// Seconds a chat request may wait for response headers before it fails.
    /// Separate from the idle timeout, which only starts once headers arrive.
    pub response_header_timeout_secs: u32,
    #[serde(default)]
    pub knowledge_embeddings: KnowledgeEmbeddingConfig,
    /// Canonical server-scoped `"{server_id}::{tool_name}"` allowlist keys.
    /// Bare tool names without a server scope are rejected by [`Self::sanitize`].
    pub always_allow_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_provider_id: Option<ProviderId>,
    pub active_provider: ProviderKind,
    pub active_model_id: String,
    pub model_params: ModelParams,
}

impl Default for AppPreferences {
    fn default() -> Self {
        Self {
            send_mode: SendMode::EnterSends,
            active_theme_name: "Shale Dark".into(),
            is_dark: true,
            ui_font_scale: 1.0,
            prose_size_px: 14.0,
            code_size_px: 13.0,
            line_height: 1.55,
            compact_density: false,
            show_perf_chip: false,
            sidebar_collapsed: false,
            inspector_collapsed: true,
            reduced_motion: false,
            always_visible_focus_rings: false,
            monthly_budget_usd: 25.0,
            budget_warning_pct: 80.0,
            confirm_over_budget_send: false,
            auto_title_mode: AutoTitleMode::ActiveModel,
            knowledge_rag_enabled: true,
            global_quick_ask_shortcut: DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.into(),
            keep_in_tray: false,
            response_header_timeout_secs: DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS,
            knowledge_embeddings: KnowledgeEmbeddingConfig::default(),
            always_allow_tools: Vec::new(),
            active_provider_id: None,
            active_provider: ProviderKind::Anthropic,
            active_model_id: DEFAULT_MODEL_ID.into(),
            model_params: ModelParams::default(),
        }
    }
}

/// Preferences recovered from a stored blob by [`AppPreferences::decode_stored`].
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedPreferences {
    /// Sanitized preferences holding every value that could be read.
    pub preferences: AppPreferences,
    /// Names of the settings that were reset because their stored value could not be
    /// trusted (nested ones as `parent.child`). Empty exactly when the blob decoded cleanly.
    pub unreadable_fields: Vec<String>,
}

impl AppPreferences {
    /// Decodes a stored preferences blob, falling back per field instead of discarding
    /// everything when one value is unreadable.
    ///
    /// Unreadable fields take their default, except those that guard permissions, spend, or
    /// what is sent to a provider: these take their restrictive value
    /// (see [`Self::restrict_unreadable_field`]).
    #[must_use]
    pub fn decode_stored(raw: &str) -> DecodedPreferences {
        // Serde also reads a struct from a JSON array, so `[]` would pass as all defaults.
        // Shale only ever writes an object: anything else is damage.
        let decoded = raw
            .trim_start()
            .starts_with('{')
            .then(|| serde_json::from_str::<Self>(raw).ok())
            .flatten();
        let (mut preferences, unreadable_fields) = match decoded {
            Some(preferences) => (preferences, Vec::new()),
            None => Self::recover_fields(raw),
        };
        preferences.sanitize();
        DecodedPreferences {
            preferences,
            unreadable_fields,
        }
    }

    /// Slow path of [`Self::decode_stored`] for a blob that failed a plain deserialize.
    fn recover_fields(raw: &str) -> (Self, Vec<String>) {
        use serde_json::{Map, Value};

        let decodes = |key: &str, value: &Value| {
            let single = Map::from_iter([(key.to_owned(), value.clone())]);
            serde_json::from_value::<Self>(Value::Object(single)).is_ok()
        };

        let mut merged = match serde_json::to_value(Self::default()) {
            Ok(Value::Object(defaults)) => defaults,
            _ => Map::new(),
        };
        let mut unreadable = Vec::new();

        if let Ok(Value::Object(stored)) = serde_json::from_str::<Value>(raw) {
            for (key, value) in stored {
                if decodes(&key, &value) {
                    merged.insert(key, value);
                    continue;
                }
                // Recover inside nested structs too, so that an unknown reasoning effort
                // does not take the custom system prompt with it.
                if let (Value::Object(mut nested), Some(Value::Object(nested_defaults))) =
                    (value, merged.get(&key))
                {
                    let mut nested_unreadable = Vec::new();
                    for (sub_key, sub_value) in &mut nested {
                        let mut candidate = nested_defaults.clone();
                        candidate.insert(sub_key.clone(), sub_value.clone());
                        if !decodes(&key, &Value::Object(candidate)) {
                            *sub_value = nested_defaults.get(sub_key).cloned().unwrap_or_default();
                            nested_unreadable.push(format!("{key}.{sub_key}"));
                        }
                    }
                    let nested = Value::Object(nested);
                    if !nested_unreadable.is_empty() && decodes(&key, &nested) {
                        merged.insert(key, nested);
                        unreadable.append(&mut nested_unreadable);
                        continue;
                    }
                }
                unreadable.push(key);
            }
        } else {
            // Not a JSON object at all: nothing can be recovered.
            unreadable.extend(merged.keys().cloned());
        }

        if unreadable.is_empty() {
            // Every value is readable by itself, yet the blob as a whole is not (for example a
            // duplicated key). The culprit is unknown, so do not trust the guarded settings.
            unreadable.extend(Self::GUARDED_FIELDS.iter().map(|&field| field.to_owned()));
        }

        // Map order depends on serde_json's `preserve_order` feature, so report a fixed one.
        unreadable.sort();

        let mut preferences =
            serde_json::from_value::<Self>(Value::Object(merged)).unwrap_or_default();
        for field in &unreadable {
            preferences.restrict_unreadable_field(field);
        }
        (preferences, unreadable)
    }

    /// Fields whose fallback must not grant more than the user agreed to.
    const GUARDED_FIELDS: &'static [&'static str] = &[
        "always_allow_tools",
        "confirm_over_budget_send",
        "knowledge_rag_enabled",
    ];

    /// Fails closed for a guarded field that could not be read. The regular defaults of
    /// `confirm_over_budget_send` and `knowledge_rag_enabled` are the permissive choice, so
    /// using them could undo a protection that the user had turned on.
    fn restrict_unreadable_field(&mut self, field: &str) {
        match field {
            // Drop the whole list rather than guess which grants were meant.
            "always_allow_tools" => self.always_allow_tools.clear(),
            "confirm_over_budget_send" => self.confirm_over_budget_send = true,
            "knowledge_rag_enabled" => self.knowledge_rag_enabled = false,
            _ => {}
        }
    }

    /// Applies the settings that differ between `before` and `after`, keeping all others.
    ///
    /// Settings that only make sense together (provider and model, theme and its brightness)
    /// are taken together. Tool grants are never touched: [`AppCommand::SetToolAlwaysAllow`]
    /// is the command that changes them.
    pub fn apply_changes(&mut self, before: &Self, after: &Self) {
        use serde_json::{Value, to_value};

        fn merge_changed(target: &mut Value, before: &Value, after: &Value) {
            if let (Value::Object(target), Value::Object(before), Value::Object(after)) =
                (&mut *target, before, after)
            {
                for (key, value) in after {
                    let old = before.get(key).unwrap_or(&Value::Null);
                    if old != value {
                        let slot = target.entry(key.clone()).or_insert(Value::Null);
                        merge_changed(slot, old, value);
                    }
                }
            } else {
                *target = after.clone();
            }
        }

        if let (Ok(mut merged), Ok(old), Ok(new)) =
            (to_value(&*self), to_value(before), to_value(after))
        {
            merge_changed(&mut merged, &old, &new);
            match serde_json::from_value::<Self>(merged) {
                Ok(merged) => {
                    let grants = std::mem::take(&mut self.always_allow_tools);
                    *self = Self {
                        always_allow_tools: grants,
                        ..merged
                    };
                }
                // Both sides are valid preferences, so every mix of their fields is too.
                Err(err) => debug_assert!(false, "merged preferences do not decode: {err}"),
            }
        }

        let model = |preferences: &Self| {
            (
                preferences.active_provider_id,
                preferences.active_provider,
                preferences.active_model_id.clone(),
            )
        };
        if model(before) != model(after) {
            (
                self.active_provider_id,
                self.active_provider,
                self.active_model_id,
            ) = model(after);
        }
        if (before.is_dark, &before.active_theme_name) != (after.is_dark, &after.active_theme_name)
        {
            self.is_dark = after.is_dark;
            self.active_theme_name.clone_from(&after.active_theme_name);
        }
        self.sanitize();
    }

    /// Clamps numeric fields to safe ranges and strips any unscoped or duplicate
    /// entries from [`Self::always_allow_tools`].
    pub fn sanitize(&mut self) {
        if !self.ui_font_scale.is_finite() {
            self.ui_font_scale = 1.0;
        } else {
            self.ui_font_scale = self.ui_font_scale.clamp(0.85, 1.40);
        }

        if !self.prose_size_px.is_finite() {
            self.prose_size_px = 14.0;
        } else {
            self.prose_size_px = self.prose_size_px.clamp(12.0, 20.0);
        }

        if !self.code_size_px.is_finite() {
            self.code_size_px = 13.0;
        } else {
            self.code_size_px = self.code_size_px.clamp(11.0, 18.0);
        }

        if !self.line_height.is_finite() {
            self.line_height = 1.55;
        } else {
            self.line_height = self.line_height.clamp(1.3, 1.9);
        }

        if !self.monthly_budget_usd.is_finite() || self.monthly_budget_usd < 0.0 {
            self.monthly_budget_usd = 0.0;
        }

        if !self.budget_warning_pct.is_finite() {
            self.budget_warning_pct = 80.0;
        } else {
            self.budget_warning_pct = self.budget_warning_pct.clamp(1.0, 100.0);
        }

        if self.active_theme_name.trim().is_empty() {
            self.active_theme_name = if self.is_dark {
                "Shale Dark".into()
            } else {
                "Shale Light".into()
            };
        }

        let trimmed_shortcut = self.global_quick_ask_shortcut.trim();
        if trimmed_shortcut.is_empty() {
            self.global_quick_ask_shortcut = DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.into();
        } else if trimmed_shortcut.len() != self.global_quick_ask_shortcut.len() {
            self.global_quick_ask_shortcut = trimmed_shortcut.to_owned();
        }
        self.response_header_timeout_secs = self.response_header_timeout_secs.clamp(
            MIN_RESPONSE_HEADER_TIMEOUT_SECS,
            MAX_RESPONSE_HEADER_TIMEOUT_SECS,
        );
        self.knowledge_embeddings.sanitize();

        let mut deduped = Vec::with_capacity(self.always_allow_tools.len());
        for raw in std::mem::take(&mut self.always_allow_tools) {
            let trimmed = raw.trim();
            if parse_scoped_tool_key(trimmed).is_some()
                && !deduped.iter().any(|existing| existing == trimmed)
            {
                deduped.push(trimmed.to_owned());
            }
        }
        self.always_allow_tools = deduped;
    }
}

/// Summary of a registered local knowledge folder surfaced to the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeFolderSummary {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub enabled: bool,
    pub doc_count: u64,
    pub chunk_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_indexed_at: Option<DateTime<Utc>>,
}

/// Single retrieved knowledge passage citation attached to an assistant turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeCitation {
    /// 1-indexed citation number (`[1]`, `[2]`, …).
    pub citation_index: usize,
    /// Owning knowledge folder identifier.
    pub folder_id: String,
    /// Display name of the owning knowledge folder.
    #[serde(default)]
    pub folder_name: String,
    /// Forward-slash-normalized path relative to the knowledge folder root.
    pub relative_path: String,
    /// 1-indexed inclusive starting line number.
    pub start_line: usize,
    /// 1-indexed inclusive ending line number.
    pub end_line: usize,
    /// Retrieved passage text corresponding to `start_line..=end_line`.
    pub excerpt: String,
    /// Combined hybrid retrieval score (higher is more relevant).
    pub score: f32,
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
    pub skipped: u64,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Live `@knowledge` passage preview hit returned for composer autocomplete.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgePreviewHit {
    pub folder_id: String,
    pub folder_name: String,
    pub relative_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub excerpt: String,
    pub score: f32,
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

/// Commands emitted by the UI thread and handled asynchronously off-thread.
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
    },
    /// Cancels an active generation stream.
    StopGeneration {
        conversation_id: ConversationId,
        message_id: Option<MessageId>,
    },
    /// Cancels an active Arena session without affecting chat streams or other sessions.
    StopArena { session_id: ArenaSessionId },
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
    /// Streams an ephemeral Quick Ask response in place inside the Quick Ask overlay.
    RunQuickAsk {
        request_id: u64,
        prompt: String,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: String,
        params: ModelParams,
    },
    /// Cancels the active in-place Quick Ask stream, if any.
    CancelQuickAsk { request_id: Option<u64> },
    /// Promotes a Quick Ask (or Arena) exchange into a full persisted conversation.
    PromoteQuickAsk {
        /// Optional pre-allocated conversation ID so the initiating window can
        /// correlate the resulting `ConversationLoaded` event without hijacking
        /// other open windows.
        conversation_id: Option<ConversationId>,
        prompt: String,
        response: String,
        provider: ProviderKind,
        model_id: String,
        usage: Option<TokenUsage>,
        latency: Option<ResponseLatency>,
    },
    /// Executes an FTS5 full-text search across stored conversations, scoped
    /// to the originating window and monotonic per-window request sequence.
    SearchConversations {
        window_id: WindowId,
        request_seq: u64,
        query: String,
        limit: usize,
    },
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
    /// Creates a sidebar folder.
    CreateFolder { name: String },
    /// Renames a sidebar folder.
    RenameFolder { folder_id: FolderId, name: String },
    /// Deletes a sidebar folder, leaving its conversations unfiled.
    DeleteFolder { folder_id: FolderId },
    /// Moves a conversation into a folder (or `None` to unfile it).
    MoveConversationToFolder {
        conversation_id: ConversationId,
        folder_id: Option<FolderId>,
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
    /// Grants or revokes server-scoped `Always allow` permission for `(server_id, tool_name)`.
    SetToolAlwaysAllow {
        server_id: String,
        tool_name: String,
        allowed: bool,
    },
    /// Fetches the latest available models from a provider.
    RefreshModels {
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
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
    /// Exports a conversation to Markdown or JSON on disk.
    ExportConversation {
        conversation_id: ConversationId,
        format: ExportFormat,
        destination_path: String,
        /// Replaces an existing file at `destination_path`. Set this only after the user
        /// confirmed replacing that exact file, for example in a native save dialog.
        ///
        /// Otherwise, and always when the path is not absolute, an existing file is kept
        /// and the export gets a numbered name such as `name (2).md`.
        overwrite_existing: bool,
    },
    /// Exports an artifact revision's raw content to a file on disk off the UI thread.
    ///
    /// Never replaces an existing file: a taken name gets a number instead.
    ExportArtifact { filename: String, content: String },
    /// Imports a ChatGPT `conversations.json` archive into the local SQLite database.
    ImportChatGpt { source_path: String },
    /// Auto-detects and imports any supported 8-format chat archive.
    ImportAuto { source_path: String },
    /// Imports MCP servers and/or provider configs from an external app/IDE JSON file.
    ImportExternalConfig { source_path: String },
    /// Concurrently probes local loopback inference runtimes (Ollama, LM Studio, vLLM, etc.).
    DiscoverLocalRuntimes,
    /// Registers and indexes a local folder into the offline knowledge base.
    AddKnowledgeFolder { path: String },
    /// Removes a registered knowledge folder and its indexed chunks.
    RemoveKnowledgeFolder { folder_id: String },
    /// Enables or disables a knowledge folder for RAG retrieval.
    ToggleKnowledgeFolder { folder_id: String, enabled: bool },
    /// Incrementally re-indexes an existing knowledge folder.
    ReindexKnowledgeFolder { folder_id: String },
    /// Sends one test request to a semantic embeddings endpoint and reports the
    /// vector dimensions or the error via [`CoreEvent::Notification`].
    TestKnowledgeEmbeddings { config: KnowledgeEmbeddingConfig },
    /// Ingests local files (text, code, Markdown, PDF, images) or indexes dropped
    /// folders off-thread, emitting [`CoreEvent::ContextAttachmentReady`].
    AttachFiles { paths: Vec<String> },
    /// Fetches and extracts readable text from a public URL off-thread with SSRF
    /// validation and a 512 KiB cap, emitting [`CoreEvent::ContextAttachmentReady`].
    FetchUrlContext { url: String },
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
    /// Persists user workspace preferences under `ui.preferences.v1`.
    SavePreferences { preferences: AppPreferences },
    /// Saves only what changed from each of `states` to the next, on top of the stored
    /// preferences. Sent by a window that has not received them yet: its other settings are
    /// defaults, which [`Self::SavePreferences`] would write over the stored ones.
    ///
    /// Starts with the defaults and holds every change made since, because the engine may have
    /// refused the earlier ones. Applying a change a second time does no harm.
    SavePreferenceChanges { states: Vec<AppPreferences> },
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
    /// Removes an MCP server definition.
    DeleteMcpServer { server_id: String },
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
    /// Non-destructively summarizes and compacts the active conversation branch into
    /// a clean continuation branch (preserving 100% of original messages in SQLite).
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
    },
    /// Updates the monthly spend guardrail budget and optional warning/confirmation rules.
    UpdateMonthlyBudget {
        monthly_budget_usd: f64,
        warning_pct: Option<f64>,
        confirm_over_budget: Option<bool>,
    },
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
    /// Incremental sidebar upsert for a single conversation summary.
    ///
    /// Emitted instead of resending the entire conversation list via
    /// [`CoreEvent::ConversationsLoaded`] after single-conversation mutations
    /// or completed turns.
    ConversationSummaryUpdated { summary: ConversationSummary },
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
    /// Incremental streamed text delta for an in-place Quick Ask request.
    QuickAskDelta {
        request_id: u64,
        text_delta: String,
        reasoning_delta: Option<String>,
    },
    /// An in-place Quick Ask stream finished (completed or cancelled).
    QuickAskCompleted {
        request_id: u64,
        usage: Option<TokenUsage>,
        latency: Option<ResponseLatency>,
        status: MessageStatus,
    },
    /// An in-place Quick Ask stream failed with an actionable, secret-free error message.
    QuickAskError { request_id: u64, error: String },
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
    /// Full-text search hits returned along with server-side query latency,
    /// scoped to the originating window and request sequence.
    SearchResults {
        window_id: WindowId,
        request_seq: u64,
        query: String,
        hits: Vec<SearchHit>,
        elapsed_ms: u64,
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
    /// Configured providers and which providers have a saved keychain or env credential.
    ProvidersUpdated {
        providers: Vec<ProviderConfig>,
        configured_keys: Vec<ProviderKind>,
        #[serde(default)]
        configured_provider_ids: Vec<ProviderId>,
    },
    /// Assistant presets updated.
    PresetsUpdated {
        presets: Vec<AssistantPreset>,
        active_preset_id: Option<PresetId>,
    },
    /// Reusable `/` slash-command prompt templates updated.
    PromptTemplatesUpdated { templates: Vec<PromptTemplate> },
    /// Persisted user preferences loaded or updated.
    PreferencesLoaded { preferences: AppPreferences },
    /// A change of the preferences was not saved. A notification tells the user why.
    PreferencesNotSaved,
    /// Registered local knowledge folders list updated.
    KnowledgeFoldersUpdated {
        folders: Vec<KnowledgeFolderSummary>,
    },
    /// A knowledge folder finished incremental indexing.
    KnowledgeFolderIndexed {
        folder_id: String,
        files_indexed: usize,
        chunks_indexed: usize,
        elapsed_ms: u64,
    },
    /// Retrieved local knowledge citations attached to an assistant message.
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
    ContextAttachmentReady {
        attachment: Attachment,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_url: Option<String>,
    },
    /// An off-thread file ingestion or `@url` fetch failed cleanly without blocking the UI.
    ContextAttachmentFailed {
        label: String,
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_url: Option<String>,
    },
    /// Manual opt-in release update check completed.
    UpdateCheckCompleted { status: UpdateCheckStatus },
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
    /// Universal chat migration import completed.
    ImportCompleted { summary: ImportSummary },
    /// Refreshed cost and token analytics summary for `period`.
    CostSummaryUpdated {
        #[serde(default)]
        period: CostPeriod,
        summary: CostSummary,
        /// Rolling 30-day ("This month") spend summary used by the sidebar
        /// meter so it stays independent of the Settings period chip.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        monthly_summary: Option<CostSummary>,
    },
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
    /// User-facing status toast notification.
    Notification {
        level: NotificationLevel,
        title: String,
        message: String,
    },
}
