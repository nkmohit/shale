//! Bidirectional command and event protocol decoupling `shale-ui` from I/O engines.
//!
//! The UI sends [`AppCommand`] messages to the background engine and renders state
//! updates driven exclusively by incoming [`CoreEvent`] notifications.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::analytics::{CostPeriod, CostSummary, SearchHit};
use crate::arena::{ArenaColumn, ArenaSession, ArenaSessionSummary};
use crate::artifact::{
    ARTIFACT_PANE_DEFAULT_WIDTH, ARTIFACT_PANE_MAX_WIDTH, ARTIFACT_PANE_MIN_WIDTH,
};
use crate::context_budget::SpendScope;
use crate::draft::{ComposerTarget, UnsentDraft};
use crate::elicitation::{ElicitationRequest, ElicitationResponse};
use crate::folder_setup::{FolderSaveOutcome, FolderSettings, ImportedSetupOffer};
use crate::html_export::{HtmlExportOptions, HtmlExportReport};
use crate::ids::{
    ArenaSessionId, AttachmentId, ConversationId, ElicitationId, FolderId, McpRequestId, MessageId,
    PresetId, ProviderId, ToolCallId, VoiceSessionId, WindowId,
};
use crate::image_tokens::ImageSize;
use crate::library::{LibraryImportChoices, LibraryTransferUpdate};
use crate::local_models::{InstalledLocalModel, LocalModelPullOutcome, LocalModelPullProgress};
use crate::local_runtime::OllamaSettings;
use crate::locale::UiLocale;
use crate::mcp::{
    McpServerAuth, McpServerConfig, McpServerStatus, McpToolSpec, ToolCallRecord,
    parse_scoped_tool_key,
};
use crate::mcp_context::{McpCatalog, McpCompletionRef};
use crate::preset::AssistantPreset;
use crate::prompts::{PromptImportMode, PromptTemplate};
use crate::provider::{
    DEFAULT_ANTHROPIC_FAST_MODEL_ID, DEFAULT_GOOGLE_FAST_MODEL_ID, DEFAULT_MODEL_ID,
    DEFAULT_OPENAI_FAST_MODEL_ID, ModelInfo, ModelParams, ModelPricing, ProviderConfig,
    ProviderKind, ResponseLatency, SecretKey, TokenUsage,
};
use crate::rating::{ModelRatings, RatedReply, ReplyRating};
use crate::reply_pricing::{ProviderPrice, ReplyPricing};
use crate::save::{FileIdentity, SavePermission};
use crate::theme::ShaleThemeTokens;
use crate::tree::{
    Attachment, Conversation, ConversationTree, Folder, Message, MessageStatus, ModelBinding,
    web_origin,
};
use crate::usage_by_day::UsageByDay;
use crate::vision::ModelVisionSupport;
use crate::voice::{AudioCapability, DictationStatus, ReadAloudStatus, VoiceConfig};
use crate::web_search::{BUILTIN_WEB_SERVER_ID, WebSearchBackend, WebSearchConfig};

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

    /// Returns the model that a title request is sent to and billed for, given the chat's
    /// provider and active model.
    ///
    /// The engine sends the request with this model and the over-budget question names it, so
    /// both must call this function. `Off` only disables automatic titles: a title that the
    /// user asks for still uses the active model.
    #[must_use]
    pub const fn title_model_id(self, provider: ProviderKind, active_model_id: &str) -> &str {
        match (self, provider) {
            (Self::FastModel, ProviderKind::Anthropic) => DEFAULT_ANTHROPIC_FAST_MODEL_ID,
            (Self::FastModel, ProviderKind::OpenAi) => DEFAULT_OPENAI_FAST_MODEL_ID,
            (Self::FastModel, ProviderKind::Google) => DEFAULT_GOOGLE_FAST_MODEL_ID,
            // These providers have no fixed fast model.
            (
                Self::FastModel,
                ProviderKind::OpenRouter
                | ProviderKind::Ollama
                | ProviderKind::LmStudio
                | ProviderKind::OpenAiCompatible,
            )
            | (Self::Off | Self::ActiveModel, _) => active_model_id,
        }
    }
}

/// How long toast notifications stay visible before dismissing themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationDuration {
    /// Built-in durations, which depend on the notification level.
    #[default]
    Standard,
    /// Ten times the built-in durations, the minimum adjustable range in WCAG 2.2.1.
    Extended,
    /// Notifications stay until the user dismisses them or newer ones replace them.
    UntilDismissed,
}

impl NotificationDuration {
    /// Every option, in settings display order.
    pub const ALL: [Self; 3] = [Self::Standard, Self::Extended, Self::UntilDismissed];

    /// Human-readable display label for settings pickers.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::Extended => "10x longer",
            Self::UntilDismissed => "Until dismissed",
        }
    }

    /// Applies this preference to a built-in duration. `None` means no timeout.
    #[must_use]
    pub const fn apply(self, standard_ms: u64) -> Option<u64> {
        match self {
            Self::Standard => Some(standard_ms),
            Self::Extended => Some(standard_ms.saturating_mul(10)),
            Self::UntilDismissed => None,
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

    /// Host (and port) that indexed text is sent to, or `None` when embeddings are
    /// not configured. For display only: the path, query and any credentials
    /// embedded in the URL are left out.
    #[must_use]
    pub fn endpoint_host(&self) -> Option<&str> {
        if !self.is_configured() {
            return None;
        }
        let url = self.endpoint_url.trim();
        let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
        let authority = after_scheme
            .split(['/', '\\', '?', '#'])
            .next()
            .unwrap_or_default();
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        Some(if host.is_empty() {
            "the configured endpoint"
        } else {
            host
        })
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
    /// Interface language. English until the user chooses another one.
    pub language: UiLocale,
    pub send_mode: SendMode,
    pub active_theme_name: String,
    pub is_dark: bool,
    /// Follow the system's light or dark setting by switching between
    /// [`Self::system_light_theme`] and [`Self::system_dark_theme`]. Off by default, so that
    /// profiles saved before this setting existed keep the theme they had. New profiles turn
    /// it on, see [`Self::for_new_profile`].
    pub theme_follows_system: bool,
    pub system_light_theme: String,
    pub system_dark_theme: String,
    pub ui_font_scale: f32,
    pub prose_size_px: f32,
    pub code_size_px: f32,
    pub line_height: f32,
    pub compact_density: bool,
    pub show_perf_chip: bool,
    /// Whether message headers show the time each message was sent.
    pub show_timestamps: bool,
    pub sidebar_collapsed: bool,
    pub inspector_collapsed: bool,
    pub artifact_pane_open: bool,
    pub artifact_pane_width_px: f32,
    /// Whether a launch opens the chat that was used last instead of a new one.
    pub restore_last_conversation: bool,
    pub reduced_motion: bool,
    pub always_visible_focus_rings: bool,
    pub monthly_budget_usd: f64,
    /// Monthly spend warning threshold percentage (`1.0..=100.0`, default `80.0`).
    pub budget_warning_pct: f64,
    /// When `true`, ask for explicit confirmation before sending when monthly spend >= 100% of budget.
    pub confirm_over_budget_send: bool,
    /// Prices the user has set for servers whose cost Shale cannot know.
    ///
    /// Owned by the engine, which ignores the value in [`AppCommand::SavePreferences`].
    /// Changed with [`AppCommand::SetProviderPrice`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_prices: Vec<ProviderPrice>,
    /// Smart conversation auto-titling mode.
    pub auto_title_mode: AutoTitleMode,
    /// How long toast notifications stay visible.
    pub notification_duration: NotificationDuration,
    /// Whether Shale may post system notifications while it is not in front.
    pub system_notifications: bool,
    pub knowledge_rag_enabled: bool,
    /// Canonical portable accelerator string for the global Quick Ask shortcut
    /// (e.g. `"CmdOrCtrl+Shift+Space"` or `"Alt+Space"`).
    pub global_quick_ask_shortcut: String,
    /// Reserved: nothing acts on it and no control changes it. Shale has no tray or menu
    /// bar item, so staying resident would leave a process the user can neither see nor
    /// quit. The field keeps a value saved by an earlier version from being dropped.
    pub keep_in_tray: bool,
    /// Seconds a chat request may wait for response headers before it fails.
    /// Separate from the idle timeout, which only starts once headers arrive.
    pub response_header_timeout_secs: u32,
    /// Context size and residency choices for each Ollama provider card.
    pub ollama: BTreeMap<ProviderId, OllamaSettings>,
    #[serde(default)]
    pub knowledge_embeddings: KnowledgeEmbeddingConfig,
    /// Built-in web search toggle and backend selection (never contains API keys).
    pub web_search: WebSearchConfig,
    /// Dictation and read-aloud endpoints and engine choice.
    pub voice: VoiceConfig,
    /// Canonical server-scoped `"{server_id}::{tool_name}"` allowlist keys.
    /// Bare tool names without a server scope are rejected by [`Self::sanitize`].
    pub always_allow_tools: Vec<String>,
    /// SHA-256 fingerprint of what the user approved, per
    /// [`Self::always_allow_tools`] key: the tool definition and the server
    /// transport, as in [`crate::McpToolSpec::saved_grant_binding`].
    ///
    /// Owned by the engine, which ignores the value in
    /// [`AppCommand::SavePreferences`]. A key without a fingerprint (saved by an
    /// older version, for example) never grants auto-approval.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub always_allow_schema_fingerprints: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_provider_id: Option<ProviderId>,
    /// Whether [`Self::active_provider_id`] was chosen for exactly this selection.
    /// `false` in rows written by versions that kept the previous provider after a preset
    /// switch, so an ID from them can point at the wrong OpenAI-compatible endpoint.
    #[serde(default)]
    pub active_provider_id_is_exact: bool,
    /// Whether the user picked the model by hand. The active preset then no longer decides which
    /// provider the selection means, even if it names the same model.
    #[serde(default)]
    pub active_model_was_picked: bool,
    /// Address of the scanned local server that the model was picked from, if the server had no
    /// provider card. The selection stays undecided until a card with this address exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_scanned_url: Option<String>,
    pub active_provider: ProviderKind,
    pub active_model_id: String,
    /// `true` if Shale chose the model because the untouched default of a new installation could
    /// not be used, and the user has not picked one since.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub active_model_is_stand_in: bool,
    pub model_params: ModelParams,
}

impl Default for AppPreferences {
    fn default() -> Self {
        Self {
            language: UiLocale::En,
            send_mode: SendMode::EnterSends,
            active_theme_name: "Shale Dark".into(),
            is_dark: true,
            theme_follows_system: false,
            system_light_theme: DEFAULT_SYSTEM_LIGHT_THEME.into(),
            system_dark_theme: DEFAULT_SYSTEM_DARK_THEME.into(),
            ui_font_scale: 1.0,
            prose_size_px: 14.0,
            code_size_px: 13.0,
            line_height: 1.55,
            compact_density: false,
            show_perf_chip: false,
            show_timestamps: true,
            sidebar_collapsed: false,
            inspector_collapsed: true,
            artifact_pane_open: false,
            artifact_pane_width_px: ARTIFACT_PANE_DEFAULT_WIDTH,
            restore_last_conversation: true,
            reduced_motion: false,
            always_visible_focus_rings: false,
            monthly_budget_usd: 25.0,
            budget_warning_pct: 80.0,
            confirm_over_budget_send: false,
            provider_prices: Vec::new(),
            auto_title_mode: AutoTitleMode::ActiveModel,
            notification_duration: NotificationDuration::Standard,
            system_notifications: false,
            knowledge_rag_enabled: true,
            global_quick_ask_shortcut: DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.into(),
            keep_in_tray: false,
            response_header_timeout_secs: DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS,
            ollama: BTreeMap::new(),
            knowledge_embeddings: KnowledgeEmbeddingConfig::default(),
            web_search: WebSearchConfig::default(),
            voice: VoiceConfig::default(),
            always_allow_tools: Vec::new(),
            always_allow_schema_fingerprints: BTreeMap::new(),
            active_provider_id: None,
            active_provider_id_is_exact: false,
            active_model_was_picked: false,
            active_scanned_url: None,
            active_provider: ProviderKind::Anthropic,
            active_model_id: DEFAULT_MODEL_ID.into(),
            active_model_is_stand_in: false,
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

/// Theme used in light mode while following the system, unless another one is chosen.
pub const DEFAULT_SYSTEM_LIGHT_THEME: &str = "Shale Light";

/// Theme used in dark mode while following the system, unless another one is chosen.
pub const DEFAULT_SYSTEM_DARK_THEME: &str = "Shale Dark";

impl AppPreferences {
    /// Preferences of a profile that has never saved any. Unlike [`Self::default`], which also
    /// fills in what an older profile lacks, they follow the system's light or dark setting.
    #[must_use]
    pub fn for_new_profile() -> Self {
        Self {
            theme_follows_system: true,
            ..Self::default()
        }
    }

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
            // The default kind is a hosted service. Shale asks instead of sending anything there.
            "active_provider" | "active_provider_id" => {
                self.active_provider_id = Some(ProviderId::UNRESOLVED);
                self.active_model_was_picked = false;
            }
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
                // An empty list or `None` may be left out.
                for key in before.keys().filter(|key| !after.contains_key(*key)) {
                    target.remove(key);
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
                    let fingerprints = std::mem::take(&mut self.always_allow_schema_fingerprints);
                    *self = Self {
                        always_allow_tools: grants,
                        always_allow_schema_fingerprints: fingerprints,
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
                preferences.active_provider_id_is_exact,
                preferences.active_model_was_picked,
                preferences.active_scanned_url.clone(),
                preferences.active_provider,
                preferences.active_model_id.clone(),
                preferences.active_model_is_stand_in,
            )
        };
        if model(before) != model(after) {
            (
                self.active_provider_id,
                self.active_provider_id_is_exact,
                self.active_model_was_picked,
                self.active_scanned_url,
                self.active_provider,
                self.active_model_id,
                self.active_model_is_stand_in,
            ) = model(after);
        }
        if (before.is_dark, &before.active_theme_name) != (after.is_dark, &after.active_theme_name)
        {
            self.is_dark = after.is_dark;
            self.active_theme_name.clone_from(&after.active_theme_name);
        }
        self.sanitize();
    }

    /// Takes the settings that follow the user to other devices from `stored`, unless they
    /// differ from `base`, the values this one started from. A sync that ran since can have
    /// written newer ones.
    pub fn keep_synced_changes(&mut self, base: &Self, stored: &Self) {
        macro_rules! keep {
            ($($field:ident),+) => {$(
                if self.$field == base.$field {
                    self.$field = stored.$field;
                }
            )+};
        }
        keep!(
            send_mode,
            reduced_motion,
            always_visible_focus_rings,
            monthly_budget_usd,
            budget_warning_pct,
            confirm_over_budget_send,
            auto_title_mode
        );
    }

    /// Clamps numeric fields to safe ranges and strips any unscoped or duplicate
    /// entries from [`Self::always_allow_tools`], along with fingerprints that
    /// no longer belong to a listed tool.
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

        if !self.artifact_pane_width_px.is_finite() {
            self.artifact_pane_width_px = ARTIFACT_PANE_DEFAULT_WIDTH;
        } else {
            self.artifact_pane_width_px = self
                .artifact_pane_width_px
                .clamp(ARTIFACT_PANE_MIN_WIDTH, ARTIFACT_PANE_MAX_WIDTH);
        }

        if !self.monthly_budget_usd.is_finite() || self.monthly_budget_usd < 0.0 {
            self.monthly_budget_usd = 0.0;
        }

        self.provider_prices.retain(ProviderPrice::is_valid);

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

        if self.system_light_theme.trim().is_empty() {
            self.system_light_theme = DEFAULT_SYSTEM_LIGHT_THEME.into();
        }
        if self.system_dark_theme.trim().is_empty() {
            self.system_dark_theme = DEFAULT_SYSTEM_DARK_THEME.into();
        }

        let trimmed_shortcut = self.global_quick_ask_shortcut.trim();
        if trimmed_shortcut.is_empty() {
            self.global_quick_ask_shortcut = DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.into();
        } else if trimmed_shortcut.len() != self.global_quick_ask_shortcut.len() {
            self.global_quick_ask_shortcut = trimmed_shortcut.to_owned();
        }
        for settings in self.ollama.values_mut() {
            settings.sanitize();
        }

        self.response_header_timeout_secs = self.response_header_timeout_secs.clamp(
            MIN_RESPONSE_HEADER_TIMEOUT_SECS,
            MAX_RESPONSE_HEADER_TIMEOUT_SECS,
        );
        self.knowledge_embeddings.sanitize();
        self.voice.sanitize();
        self.web_search.sanitize();

        self.model_params.temperature = self
            .model_params
            .temperature
            .filter(|value| value.is_finite())
            .map(|value| value.clamp(0.0, 2.0));
        self.model_params.top_p = self
            .model_params
            .top_p
            .filter(|value| value.is_finite())
            .map(|value| value.clamp(0.0, 1.0));
        // Earlier versions stored 0, which cut every reply to one token. Raising it to 1
        // would do the same, so it becomes "not set".
        self.model_params.max_tokens = self.model_params.max_tokens.filter(|limit| *limit > 0);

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
        let listed_tools = &self.always_allow_tools;
        self.always_allow_schema_fingerprints
            .retain(|key, _| listed_tools.contains(key));
    }
}

/// A change to one preference, applied by the engine to the preferences stored at that moment.
///
/// [`AppCommand::SavePreferences`] writes everything the sending window knows, so it can put
/// back an older value of a setting that another window has just changed. This cannot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PreferenceChange {
    SystemPrompt(Option<String>),
    MaxTokens(Option<u32>),
    Temperature(Option<f32>),
    TopP(Option<f32>),
    ShowTimestamps(bool),
}

impl PreferenceChange {
    /// Writes the new value into `preferences` and leaves every other field alone.
    pub fn apply_to(&self, preferences: &mut AppPreferences) {
        match self {
            Self::SystemPrompt(prompt) => {
                preferences.model_params.system_prompt.clone_from(prompt);
            }
            Self::MaxTokens(limit) => preferences.model_params.max_tokens = *limit,
            Self::Temperature(temperature) => {
                preferences.model_params.temperature = *temperature;
            }
            Self::TopP(top_p) => preferences.model_params.top_p = *top_p,
            Self::ShowTimestamps(show) => preferences.show_timestamps = *show,
        }
    }

    /// The value that `preferences` hold for the setting this changes.
    #[must_use]
    pub fn value_in(&self, preferences: &AppPreferences) -> Self {
        let params = &preferences.model_params;
        match self {
            Self::SystemPrompt(_) => Self::SystemPrompt(params.system_prompt.clone()),
            Self::MaxTokens(_) => Self::MaxTokens(params.max_tokens),
            Self::Temperature(_) => Self::Temperature(params.temperature),
            Self::TopP(_) => Self::TopP(params.top_p),
            Self::ShowTimestamps(_) => Self::ShowTimestamps(preferences.show_timestamps),
        }
    }

    /// Whether `preferences` already hold the new value.
    #[must_use]
    pub fn is_applied_in(&self, preferences: &AppPreferences) -> bool {
        self.value_in(preferences) == *self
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
    /// Chunks with a semantic vector for the configured embedding model, or
    /// `None` when semantic embeddings are not configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_chunk_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_indexed_at: Option<DateTime<Utc>>,
    /// What the last completed index run left out (`None` before the first run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_report: Option<KnowledgeIndexReport>,
    #[serde(default)]
    pub index_state: KnowledgeIndexState,
    /// Approximate database space used by the index, once a run has measured it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_bytes: Option<u64>,
}

/// Whether a knowledge folder has a usable, current index.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "message", rename_all = "snake_case")]
pub enum KnowledgeIndexState {
    /// No index run has ever completed, for example because the first was interrupted.
    #[default]
    Never,
    /// The first index was stopped or cut off, and does not continue by itself.
    Stopped,
    /// An index run waits for another one to end.
    Queued,
    /// An index run is in progress.
    Indexing,
    /// The last index run completed.
    Ready,
    /// The last run did not find the folder's files at its path, for example because
    /// its drive is disconnected. The earlier index was kept.
    Unreachable,
    /// The last index run since the app started failed, with the reason.
    Failed(String),
}

/// Progress of one queued or running knowledge folder index. `total` is `0` until
/// the folder has been scanned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeIndexRun {
    pub folder_id: String,
    pub done: usize,
    pub total: usize,
}

/// Why an eligible file in a knowledge folder was not indexed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeSkipReason {
    /// Larger than the per-file size cap.
    TooLarge,
    /// Is a binary file, not text in any supported encoding.
    Binary,
    /// Holds no visible text.
    Empty,
    /// Could not be opened or read, for example locked, access denied, or on a
    /// drive that disappeared during the run.
    Unreadable,
    /// Was read, but no text could be extracted, for example an image-only PDF.
    ExtractFailed,
    /// Its content lives only in cloud storage, and reading it would download it.
    OnlineOnly,
    /// An ignore file that is online-only or cannot be read. Its directory is not
    /// scanned, because files the user excluded could end up in the index.
    IgnoreFileUnavailable,
    /// The name is not valid Unicode, so the index cannot store the path.
    UnsupportedName,
    /// A directory nested deeper than the scan goes.
    TooDeep,
}

impl KnowledgeSkipReason {
    /// Short explanation shown next to the file path.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::TooLarge => "Larger than 2 MiB",
            Self::Binary => "Binary file or unsupported text encoding",
            Self::Empty => "No text in the file",
            Self::Unreadable => "Could not be read (for example locked or access denied)",
            Self::ExtractFailed => "No text could be extracted",
            Self::OnlineOnly => "Online-only, not downloaded",
            Self::IgnoreFileUnavailable => {
                "Folder not scanned: this ignore file is online-only or could not be read"
            }
            Self::UnsupportedName => "Name is not valid Unicode",
            Self::TooDeep => "Folder is nested too deeply",
        }
    }

    /// Whether the obstacle says nothing about the file's content, so passages
    /// indexed from it earlier are still worth keeping.
    #[must_use]
    pub const fn is_temporary(self) -> bool {
        matches!(
            self,
            Self::Unreadable | Self::OnlineOnly | Self::IgnoreFileUnavailable
        )
    }
}

/// One file (or directory, with a trailing `/`) left out of an index run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeSkippedFile {
    /// Forward-slash-normalized path relative to the knowledge folder root.
    pub relative_path: String,
    pub reason: KnowledgeSkipReason,
    /// Whether passages from an earlier run, of this file or of files in this
    /// directory, are still in the index and can appear in answers.
    #[serde(default)]
    pub earlier_passages_kept: bool,
}

impl KnowledgeSkippedFile {
    /// Text shown next to the path: the reason, and whether answers can still
    /// quote what an earlier run indexed.
    #[must_use]
    pub fn status_text(&self) -> String {
        let reason = self.reason.label();
        if self.earlier_passages_kept {
            format!("{reason} · last indexed version still used")
        } else {
            reason.to_owned()
        }
    }
}

/// What the last index run of a knowledge folder left out, and why.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeIndexReport {
    /// Files left out, at most [`KnowledgeIndexReport::MAX_LISTED_FILES`].
    pub skipped_files: Vec<KnowledgeSkippedFile>,
    /// Files that could not be indexed, not counting online-only ones.
    pub failed_count: usize,
    /// Online-only files that were not downloaded.
    pub online_only_count: usize,
    /// Whether files were left out because the folder is over a size limit.
    pub truncated: bool,
    /// Eligible files found. A lower bound when `scan_incomplete` is set.
    pub eligible_files: usize,
    /// Whether the scan stopped before it had visited the whole folder.
    pub scan_incomplete: bool,
    /// Approximate database space the folder's index used after the run (`None` in
    /// reports of versions that did not measure it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_bytes: Option<u64>,
    /// Volume that held the folder. Can change when the computer restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<u64>,
    /// Whether a later run did not find the folder's files and changed nothing. The
    /// other fields then still describe the last completed run.
    #[serde(default)]
    pub unreachable: bool,
    /// When the folder itself was created, in nanoseconds since 1970. It tells whether
    /// the same folder is still at the path, where the file system records it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_created: Option<u64>,
    /// Set before an interrupted first index continues by itself, and when the user
    /// stops one, so that it does not start by itself again. A completed run resets it.
    #[serde(default)]
    pub resume_tried: bool,
}

impl KnowledgeIndexReport {
    /// Upper bound on listed paths, so a folder full of unusable files cannot
    /// bloat the database row or the event sent to every window.
    pub const MAX_LISTED_FILES: usize = 200;
}

/// A folder the user dropped or pasted, waiting for them to confirm that it may
/// be registered as a knowledge source and indexed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeFolderProposal {
    /// Canonical folder path to pass to [`AppCommand::AddKnowledgeFolder`].
    pub path: String,
    pub name: String,
    /// Upper bound on the files that indexing would cover.
    pub file_count: usize,
    /// `true` when the folder reached the per-folder file limit, so any further
    /// files would be left out.
    pub file_limit_reached: bool,
}

/// One conversation's explicit choice for a knowledge folder, taking precedence
/// over the folder's default ([`KnowledgeFolderSummary::enabled`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationKnowledgeOverride {
    pub conversation_id: ConversationId,
    pub folder_id: String,
    pub enabled: bool,
}

/// How a cited file compares with the version that a reply was based on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeFileStatus {
    /// Not checked, or the file could not be read.
    #[default]
    Unknown,
    Unchanged,
    Changed,
    /// The file does not exist any more, or its folder cannot be reached.
    Missing,
    /// The folder is not registered in Local Knowledge on this computer.
    FolderRemoved,
}

/// Single knowledge passage or web page citation attached to an assistant turn.
///
/// Saved with the reply in [`crate::Message::citations`]. The saved copy has the
/// plain name of the folder and a shortened excerpt.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeCitation {
    /// 1-indexed citation number (`[1]`, `[2]`, …).
    pub citation_index: usize,
    /// Owning knowledge folder identifier.
    pub folder_id: String,
    /// Display name of the owning knowledge folder, or `Web` for web citations.
    #[serde(default)]
    pub folder_name: String,
    /// Forward-slash-normalized path relative to the knowledge folder root, or
    /// the page title for web citations.
    pub relative_path: String,
    /// 1-indexed inclusive starting line number.
    pub start_line: usize,
    /// 1-indexed inclusive ending line number.
    pub end_line: usize,
    /// Retrieved passage text corresponding to `start_line..=end_line`.
    pub excerpt: String,
    /// Combined hybrid retrieval score (higher is more relevant).
    pub score: f32,
    /// Source page for web citations; `None` for local knowledge passages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Content hash of the whole file when it was indexed for this reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_hash: Option<String>,
    /// State of the file now. Found out again whenever a conversation is opened,
    /// so it is never saved or exported.
    #[serde(skip)]
    pub file_status: KnowledgeFileStatus,
}

impl KnowledgeCitation {
    /// Longest excerpt saved with a reply. It is enough to recognise the passage
    /// after its file has changed, without keeping a second copy of the file.
    pub const MAX_SAVED_EXCERPT_CHARS: usize = 500;

    /// Highest citation number. Numbers continue after the web sources of earlier
    /// messages, so they can be far above the number of sources of one reply.
    pub const MAX_INDEX: usize = 1023;

    /// Longest folder name, path, or page title in an export or import.
    const MAX_PORTABLE_NAME_CHARS: usize = 1024;

    /// Longest folder id or file hash in an export or import. Shale's own ones are
    /// shorter than 40 characters.
    const MAX_PORTABLE_ID_CHARS: usize = 128;

    /// Cuts `excerpt` to [`Self::MAX_SAVED_EXCERPT_CHARS`], ending it with `…`.
    pub fn shorten_excerpt(&mut self) {
        shorten(&mut self.excerpt, Self::MAX_SAVED_EXCERPT_CHARS);
    }

    /// The citations of one message that can be written to a file for others, or
    /// accepted from one, each made safe by [`Self::into_portable`].
    ///
    /// Numbers that Shale cannot have given are left out, and so is every repeated
    /// number, because the number identifies a source within its reply. This also
    /// limits a message to [`Self::MAX_INDEX`] citations.
    #[must_use]
    pub fn portable_list(citations: &[Self]) -> Vec<Self> {
        let mut used = HashSet::new();
        citations
            .iter()
            .filter(|cite| (1..=Self::MAX_INDEX).contains(&cite.citation_index))
            .cloned()
            .filter_map(Self::into_portable)
            .filter(|cite| used.insert(cite.citation_index))
            .collect()
    }

    /// Removes what must not leave this computer, or must not be trusted when it comes
    /// from another one: paths outside the folder, all of a web address but its scheme
    /// and host (the rest can be a secret link, see [`crate::Attachment::redacted_path`]),
    /// invisible characters that can make one name look like another, overlong text,
    /// and a score that JSON cannot represent.
    ///
    /// Returns `None` for a web page whose address is not a valid `http(s)` one.
    /// Applying this twice gives the same result as once.
    fn into_portable(mut self) -> Option<Self> {
        // Characters are removed first, because they could hide a `..` from the path rule.
        let name = single_line(&self.relative_path);
        if let Some(url) = &self.url {
            let origin = web_origin(&single_line(url)).filter(|origin| is_plain_origin(origin))?;
            self.relative_path = title_without_address(&name, &origin);
            self.url = Some(origin);
            self.folder_id = BUILTIN_WEB_SERVER_ID.to_owned();
            self.folder_name = "Web".to_owned();
            self.file_hash = None;
        } else {
            self.relative_path = if is_path_below_folder(&name) {
                name
            } else {
                last_path_part(&name)
            };
            self.folder_name = last_path_part(&single_line(&self.folder_name));
            self.folder_id = single_line(&self.folder_id);
            shorten(&mut self.folder_id, Self::MAX_PORTABLE_ID_CHARS);
            self.file_hash = self.file_hash.filter(|hash| {
                hash.len() <= Self::MAX_PORTABLE_ID_CHARS
                    && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
        }
        shorten(&mut self.relative_path, Self::MAX_PORTABLE_NAME_CHARS);
        shorten(&mut self.folder_name, Self::MAX_PORTABLE_NAME_CHARS);
        self.excerpt
            .retain(|c| matches!(c, '\n' | '\t') || !is_control_or_direction(c));
        self.shorten_excerpt();
        if !self.score.is_finite() {
            self.score = 0.0;
        }
        Some(self)
    }
}

/// Cuts `text` to `max` characters, ending it with `…`.
fn shorten(text: &mut String, max: usize) {
    if text.chars().nth(max).is_some() {
        *text = text.chars().take(max - 1).chain(['…']).collect();
    }
}

/// Whether `c` is a control character, a line separator, or an invisible character that
/// changes the direction of text, so that a name can look like another one.
fn is_control_or_direction(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

fn single_line(text: &str) -> String {
    text.chars()
        .filter(|c| !is_control_or_direction(*c))
        .collect()
}

/// Whether `origin`, a `scheme://host[:port]`, has only characters that a host can have.
fn is_plain_origin(origin: &str) -> bool {
    // A DNS name has at most 253 characters.
    origin.len() <= 300
        && origin.split_once("://").is_some_and(|(_, host)| {
            host.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']'))
        })
}

/// Returns `title` without the rest of an address. A page without a title is named by its
/// whole address, and a fetched page by its host and path.
fn title_without_address(title: &str, origin: &str) -> String {
    if title.trim().is_empty() {
        return origin.to_owned();
    }
    if let Some(title_origin) = web_origin(title) {
        return title_origin;
    }
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => host,
        _ => authority,
    };
    match title.split_once('/') {
        Some((start, _)) if start.eq_ignore_ascii_case(host) => format!("{start}/…"),
        _ => title.to_owned(),
    }
}

/// Removes `C:` from the start of a path part. On Windows, joining such a part replaces
/// the whole path before it.
fn without_drive(mut part: &str) -> &str {
    while let [letter, b':', ..] = part.as_bytes()
        && letter.is_ascii_alphabetic()
    {
        part = &part[2..];
    }
    part
}

/// Whether `path` is a plain `dir/file` path, in the form that indexing stores.
/// Checked as text, because a file may come from another operating system.
fn is_path_below_folder(path: &str) -> bool {
    !path.contains('\\')
        && !path.starts_with("~/")
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && without_drive(part) == part)
}

fn last_path_part(path: &str) -> String {
    path.split(['/', '\\'])
        .map(without_drive)
        .rfind(|part| !matches!(*part, "" | "." | ".."))
        .unwrap_or_default()
        .to_owned()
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
    /// Creates a sidebar folder.
    CreateFolder { name: String },
    /// Renames a sidebar folder.
    RenameFolder { folder_id: FolderId, name: String },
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
    /// Saves a generated image to the export folder off the UI thread.
    SaveImage { attachment: Box<Attachment> },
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
    /// Exports usage per day, provider, and model for `period` to a CSV file in the default
    /// export folder. Never replaces an existing file.
    ExportUsageCsv { period: CostPeriod },
    /// Imports a ChatGPT `conversations.json` archive into the local SQLite database.
    ImportChatGpt { source_path: String },
    /// Auto-detects and imports any supported 8-format chat archive.
    ImportAuto { source_path: String },
    /// Imports MCP servers and/or provider configs from an external app/IDE JSON file.
    ImportExternalConfig { source_path: String },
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

/// Events emitted by the background engine and consumed by the UI thread.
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
    /// Streaming failed with an actionable, secret-free error message.
    StreamError {
        conversation_id: ConversationId,
        message_id: MessageId,
        error: String,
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
        status: MessageStatus,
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
    },
    /// A full-text search failed. Only the originating window reports it.
    SearchFailed {
        window_id: WindowId,
        request_seq: u64,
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
    /// An HTML export was saved, or its redactions were counted.
    HtmlExportReported { report: HtmlExportReport },
    /// Universal chat migration import completed.
    ImportCompleted { summary: ImportSummary },
    /// Whether a database restore now waits for the next start.
    DatabaseRestoreChanged { prepared: bool },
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_file_text_says_when_earlier_passages_are_still_used() {
        let mut file = KnowledgeSkippedFile {
            relative_path: "notes.md".into(),
            reason: KnowledgeSkipReason::OnlineOnly,
            earlier_passages_kept: false,
        };
        assert_eq!(file.status_text(), "Online-only, not downloaded");
        file.earlier_passages_kept = true;
        assert_eq!(
            file.status_text(),
            "Online-only, not downloaded · last indexed version still used"
        );
    }

    fn portable(citation: KnowledgeCitation) -> Option<KnowledgeCitation> {
        let once = citation.into_portable()?;
        assert_eq!(once.clone().into_portable().as_ref(), Some(&once));
        Some(once)
    }

    fn portable_path(path: &str) -> String {
        portable(KnowledgeCitation {
            relative_path: path.into(),
            ..KnowledgeCitation::default()
        })
        .unwrap()
        .relative_path
    }

    fn web(title: &str, url: &str) -> Option<(String, String)> {
        let page = portable(KnowledgeCitation {
            relative_path: title.into(),
            url: Some(url.into()),
            ..KnowledgeCitation::default()
        })?;
        Some((page.relative_path, page.url.unwrap()))
    }

    #[test]
    fn portable_paths_stay_below_their_folder() {
        assert_eq!(portable_path("docs/a b.md"), "docs/a b.md");
        for (path, expected) in [
            ("/etc/passwd", "passwd"),
            ("a/../../b.md", "b.md"),
            ("a/.\u{200E}./b.md", "b.md"),
            (r"C:\Users\sam\b.md", "b.md"),
            ("a/C:/b.md", "b.md"),
            ("a/C:b.md", "b.md"),
            ("a/C:D:", "a"),
            ("..", ""),
        ] {
            assert_eq!(portable_path(path), expected, "{path}");
        }
    }

    #[test]
    fn portable_text_is_short_and_has_no_invisible_direction_changes() {
        let long = "x".repeat(5_000);
        let cleaned = portable(KnowledgeCitation {
            folder_id: long.clone(),
            folder_name: format!("do\u{202E}cs\n{long}"),
            relative_path: format!("a\u{2066}\r\n.md{long}"),
            excerpt: "one\n\ttwo\u{202E}\u{0}".into(),
            file_hash: Some(long.replace('x', "0")),
            ..KnowledgeCitation::default()
        })
        .unwrap();
        assert!(cleaned.folder_name.starts_with("docsx"));
        assert!(cleaned.relative_path.starts_with("a.mdx"));
        assert_eq!(cleaned.excerpt, "one\n\ttwo");
        assert_eq!(cleaned.folder_id.chars().count(), 128);
        assert_eq!(cleaned.folder_name.chars().count(), 1024);
        assert_eq!(cleaned.relative_path.chars().count(), 1024);
        assert_eq!(cleaned.file_hash, None);
    }

    #[test]
    fn portable_web_pages_keep_their_title_and_only_the_host() {
        let origin = "https://example.com";
        for (title, expected) in [
            ("AC/DC: a history", "AC/DC: a history"),
            (" ", origin),
            ("https://example.com/s/token", origin),
            ("example.com/s/token", "example.com/…"),
        ] {
            assert_eq!(
                web(title, "https://me:pw@example.com/s/token?key=1#x"),
                Some((expected.into(), origin.into()))
            );
        }
        assert_eq!(
            web("localhost/a", "http://localhost:8080/a").unwrap(),
            ("localhost/…".into(), "http://localhost:8080".into())
        );
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://a>b/",
            "",
        ] {
            assert_eq!(web("Title", url), None, "{url}");
        }
    }

    #[test]
    fn portable_lists_allow_high_numbers_but_no_repeated_or_impossible_ones() {
        let numbers = |numbers: &[usize]| -> Vec<usize> {
            let citations: Vec<_> = numbers
                .iter()
                .map(|&citation_index| KnowledgeCitation {
                    citation_index,
                    relative_path: "a.md".into(),
                    ..KnowledgeCitation::default()
                })
                .collect();
            KnowledgeCitation::portable_list(&citations)
                .iter()
                .map(|cite| cite.citation_index)
                .collect()
        };
        assert_eq!(numbers(&[27, 32, 27, 0, 1023, 1024]), [27, 32, 1023]);
        let many: Vec<usize> = (1..=100).collect();
        assert_eq!(numbers(&many), many);
    }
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
                })
            }
            _ => None,
        }
    }
}
