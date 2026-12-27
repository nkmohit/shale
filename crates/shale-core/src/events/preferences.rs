//! Settings of the user, how they are read from storage, and single changes to them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::artifact::{
    ARTIFACT_PANE_DEFAULT_WIDTH, ARTIFACT_PANE_MAX_WIDTH, ARTIFACT_PANE_MIN_WIDTH,
};
use crate::ids::ProviderId;
use crate::local_runtime::OllamaSettings;
use crate::locale::UiLocale;
use crate::mcp::parse_scoped_tool_key;
use crate::provider::{
    DEFAULT_ANTHROPIC_FAST_MODEL_ID, DEFAULT_GOOGLE_FAST_MODEL_ID, DEFAULT_MODEL_ID,
    DEFAULT_OPENAI_FAST_MODEL_ID, ModelParams, ProviderKind,
};
use crate::reply_pricing::ProviderPrice;
use crate::shortcut::{KeymapOverrideBlock, sanitize_keymap_overrides};
use crate::voice::VoiceConfig;
use crate::web_search::WebSearchConfig;

use super::SendMode;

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

/// Default maximum number of consecutive tool-calling rounds per turn.
pub const DEFAULT_MAX_TOOL_ROUNDS: u32 = 10;
/// Smallest accepted [`AppPreferences::max_tool_rounds`].
pub const MIN_MAX_TOOL_ROUNDS: u32 = 1;
/// Largest accepted [`AppPreferences::max_tool_rounds`].
pub const MAX_MAX_TOOL_ROUNDS: u32 = 100;

/// Default context utilization percentage at which automatic compaction runs.
pub const DEFAULT_AUTO_COMPACT_THRESHOLD_PCT: u8 = 90;
/// Smallest accepted [`AppPreferences::auto_compact_threshold_pct`].
pub const MIN_AUTO_COMPACT_THRESHOLD_PCT: u8 = 50;
/// Largest accepted [`AppPreferences::auto_compact_threshold_pct`].
pub const MAX_AUTO_COMPACT_THRESHOLD_PCT: u8 = 100;

/// How Shale handles a conversation when the active branch exceeds the model's context window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoContextMode {
    /// Ask before sending when the prompt exceeds a known context window.
    #[default]
    Off,
    /// Automatically compact older turns at `auto_compact_threshold_pct` and retry once
    /// if the provider rejects a request for exceeding its context limit.
    AutoCompact,
    /// Drop the oldest non-system, non-first-user, non-pinned turns from the outgoing request
    /// so it fits the model's context window.
    DropOldest,
}

impl AutoContextMode {
    /// Every option, in settings display order.
    pub const ALL: [Self; 3] = [Self::Off, Self::AutoCompact, Self::DropOldest];

    /// Human-readable display label for settings pickers.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Ask first",
            Self::AutoCompact => "Auto-compact",
            Self::DropOldest => "Drop oldest",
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
    /// Whether Shale checks signed GitHub releases once in the background on startup.
    /// Defaults to `false` so local/offline privacy is preserved unless the user opts in.
    #[serde(default)]
    pub check_updates_on_startup: bool,
    pub knowledge_rag_enabled: bool,
    /// Canonical portable accelerator string for the global Quick Ask shortcut
    /// (e.g. `"CmdOrCtrl+Shift+Space"` or `"Alt+Space"`).
    pub global_quick_ask_shortcut: String,
    /// Optional user overrides for in-app keyboard shortcuts, stored as Zed-compatible
    /// keymap blocks (`[{ "context": "Shale", "bindings": { ... } }]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keybindings: Vec<KeymapOverrideBlock>,
    /// Reserved: nothing acts on it and no control changes it. Shale has no tray or menu
    /// bar item, so staying resident would leave a process the user can neither see nor
    /// quit. The field keeps a value saved by an earlier version from being dropped.
    pub keep_in_tray: bool,
    /// Seconds a chat request may wait for response headers before it fails.
    /// Separate from the idle timeout, which only starts once headers arrive.
    pub response_header_timeout_secs: u32,
    /// Maximum number of consecutive tool-calling rounds per turn (`1..=100`).
    pub max_tool_rounds: u32,
    /// Automatic context-window handling when a branch exceeds the model's limit.
    pub auto_context_mode: AutoContextMode,
    /// Context utilization percentage (`50..=100`) at which [`AutoContextMode::AutoCompact`] runs.
    pub auto_compact_threshold_pct: u8,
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
            check_updates_on_startup: false,
            knowledge_rag_enabled: true,
            global_quick_ask_shortcut: DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.into(),
            keybindings: Vec::new(),
            keep_in_tray: false,
            response_header_timeout_secs: DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS,
            max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
            auto_context_mode: AutoContextMode::Off,
            auto_compact_threshold_pct: DEFAULT_AUTO_COMPACT_THRESHOLD_PCT,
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
        "check_updates_on_startup",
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
            "check_updates_on_startup" => self.check_updates_on_startup = false,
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
            auto_title_mode,
            auto_context_mode,
            auto_compact_threshold_pct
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
        sanitize_keymap_overrides(&mut self.keybindings);
        for settings in self.ollama.values_mut() {
            settings.sanitize();
        }

        self.response_header_timeout_secs = self.response_header_timeout_secs.clamp(
            MIN_RESPONSE_HEADER_TIMEOUT_SECS,
            MAX_RESPONSE_HEADER_TIMEOUT_SECS,
        );
        self.max_tool_rounds = self
            .max_tool_rounds
            .clamp(MIN_MAX_TOOL_ROUNDS, MAX_MAX_TOOL_ROUNDS);
        self.auto_compact_threshold_pct = self.auto_compact_threshold_pct.clamp(
            MIN_AUTO_COMPACT_THRESHOLD_PCT,
            MAX_AUTO_COMPACT_THRESHOLD_PCT,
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
