//! Domain types, layout constants, telemetry trackers, and auxiliary UI structs.

use std::ops::Range;
use std::sync::Arc;

use shale_core::{
    AppCommand, Attachment, ConversationId, DEFAULT_MODEL_ID, FolderId, IndexedFileEntry,
    KnowledgePreviewHit, MentionCategory, MessageId, MessageStatus, ModelParams, NotificationLevel,
    PromptTemplate, ProviderId, ProviderKind, ResponseLatency, SendMode, ShaleThemeTokens,
    TokenUsage, ToolCallId,
};

/// Callback invoked by the UI whenever user interaction emits a [`shale_core::AppCommand`].
pub type CommandCallback = Arc<dyn Fn(AppCommand) + Send + Sync>;

/// Viewport width breakpoint below which the right Inspector auto-collapses unless pinned open.
pub const INSPECTOR_AUTO_COLLAPSE_WIDTH: f32 = 1180.0;

/// Viewport width breakpoint below which opening the Artifact Pane auto-collapses the Inspector.
pub const ARTIFACT_PANE_AUTO_COLLAPSE_WIDTH: f32 = 1280.0;

/// Minimum resizable width of the right-hand Artifact / Diff Side Pane in logical pixels.
pub const ARTIFACT_PANE_MIN_WIDTH: f32 = 360.0;

/// Maximum resizable width of the right-hand Artifact / Diff Side Pane in logical pixels.
pub const ARTIFACT_PANE_MAX_WIDTH: f32 = 680.0;

/// Default width of the right-hand Artifact / Diff Side Pane in logical pixels.
pub const ARTIFACT_PANE_DEFAULT_WIDTH: f32 = 460.0;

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
    /// Expands the mention query into a category (`@file `, `@folder `, `@knowledge `, `@url `).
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
}

/// Unified entry in the Composer `/` slash-command popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashMenuItem {
    /// Reusable prompt template from [`PromptLibrary`].
    Prompt(PromptTemplate),
    /// Built-in workspace command (`/fork`, `/arena`, `/system`, `/export`, `/theme`, `/clear`).
    Action(SlashCommand),
}

impl SlashMenuItem {
    /// Display command name (including leading `/`).
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Prompt(tpl) => &tpl.command,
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
        default_model: "llama-3.3-70b-versatile",
        tagline: "Ultra-low latency LPU inference",
    },
    ProviderPreset {
        id: "deepseek",
        name: "DeepSeek",
        base_url: "https://api.deepseek.com/v1",
        default_model: "deepseek-reasoner",
        tagline: "Reasoning & code generation",
    },
    ProviderPreset {
        id: "together",
        name: "Together AI",
        base_url: "https://api.together.xyz/v1",
        default_model: "meta-llama/Llama-3.3-70B-Instruct-Turbo",
        tagline: "Open-weights serverless endpoints",
    },
    ProviderPreset {
        id: "mistral",
        name: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        default_model: "mistral-large-latest",
        tagline: "European frontier & Codestral",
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
        default_model: "llama-3.3-70b",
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
    pub enabled: bool,
}

/// Citation reference displayed as `[1]` pills and in the collapsible `Sources (N)` drawer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeCitation {
    pub index: usize,
    pub path: String,
    pub line: usize,
    pub excerpt: String,
}

/// Auto-computed semantic winner badges for a single Arena comparison column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArenaColumnBadges {
    pub fastest_ttft: bool,
    pub lowest_cost: bool,
    pub highest_tps: bool,
}

/// Queued outgoing message awaiting a persisted conversation ID from [`CoreEvent::ConversationLoaded`].
#[derive(Debug, Clone)]
pub struct PendingSend {
    pub content: String,
    pub attachments: Vec<Attachment>,
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub model_id: String,
    pub params: ModelParams,
    pub use_knowledge: bool,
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
}

/// Ephemeral state for the Spotlight-style Quick Ask overlay or dedicated window.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickAskState {
    pub prompt: String,
    /// Prompt text that `response` / `error` / `latency` / `usage` / `response_status` belong to.
    pub answered_prompt: Option<String>,
    pub response: String,
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub model_id: String,
    pub model_picker_open: bool,
    pub custom_model_selected: bool,
    pub is_streaming: bool,
    pub latency: Option<ResponseLatency>,
    pub usage: Option<TokenUsage>,
    pub response_status: Option<MessageStatus>,
    pub active_request_id: Option<u64>,
    pub next_request_id: u64,
    pub error: Option<String>,
}

impl QuickAskState {
    /// Clears the ephemeral in-place answer, error, latency, usage, and provenance.
    pub fn clear_answer(&mut self) {
        self.answered_prompt = None;
        self.response.clear();
        self.error = None;
        self.latency = None;
        self.usage = None;
        self.response_status = None;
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
            && self.answered_prompt.as_deref().map(str::trim) == Some(trimmed)
    }
}

impl Default for QuickAskState {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            answered_prompt: None,
            response: String::new(),
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: DEFAULT_MODEL_ID.into(),
            model_picker_open: false,
            custom_model_selected: false,
            is_streaming: false,
            latency: None,
            usage: None,
            response_status: None,
            active_request_id: None,
            next_request_id: 1,
            error: None,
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

/// Returns the default auto-dismiss duration in milliseconds for a notification level.
#[must_use]
pub const fn default_toast_duration_ms(level: NotificationLevel) -> u64 {
    match level {
        NotificationLevel::Info | NotificationLevel::Success => TOAST_INFO_DURATION_MS,
        NotificationLevel::Warning => TOAST_WARNING_DURATION_MS,
        NotificationLevel::Error => TOAST_ERROR_DURATION_MS,
    }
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
}

/// Side effects requested by [`ShaleUiState::apply_core_event`] for the view layer.
#[derive(Debug, Default)]
pub struct CoreEventEffect {
    pub reset_scroller: Option<usize>,
    pub remeasure_row: Option<usize>,
    pub scroll_to_end: bool,
    pub scroll_to_row: Option<usize>,
    pub imported_theme: Option<ShaleThemeTokens>,
    pub apply_preferences_theme: Option<(String, bool, f32)>,
    pub sync_send_mode: Option<SendMode>,
    pub sync_monthly_budget: Option<f64>,
    pub sync_knowledge_embeddings: bool,
    pub sync_provider_urls: bool,
    pub sync_model_params: bool,
    pub auto_approve_tool_call: Option<(ConversationId, MessageId, ToolCallId)>,
    pub flush_pending_send: Option<ConversationId>,
    pub open_quick_ask: bool,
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

/// A single flattened display row in the virtualized sidebar list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarDisplayRow {
    /// Inline input row when creating a new folder.
    CreateFolderInput,
    /// Static section heading (`"PINNED"`, `"TODAY"`, `"YESTERDAY"`, `"EARLIER"`).
    SectionHeader(&'static str),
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
    /// Conversation row with its index in `conversations`, keyboard-nav flat index,
    /// recency flag, folder-indentation flag, and cached relative time label.
    Conversation {
        conversation_index: usize,
        conversation_id: ConversationId,
        flat_index: usize,
        is_today: bool,
        in_folder: bool,
        relative_time: String,
    },
}
