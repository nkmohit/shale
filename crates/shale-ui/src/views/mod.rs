//! Root GPUI workspace view (`ShaleRootView`) coordinating all modes, panels, overlays, and inputs.

pub(crate) mod a11y;
pub mod activity;
mod answer_guard;
mod approval_args;
mod approval_keys;
mod arena;
mod arena_history;
mod arena_params;
mod artifact_pane;
mod attachments;
mod composer;
pub(crate) mod composer_drafts;
mod composer_paste;
mod composer_turn;
pub mod damaged_database;
mod delete_confirm;
mod elicitation;
mod empty_state;
mod folder_setup;
mod generated_image;
mod html_export;
mod inspector;
mod knowledge;
mod lazy_inputs;
mod library;
mod local_models;
mod mcp_context;
pub(crate) mod model_markdown;
mod notification_history;
pub mod overlays;
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
mod primary_selection;
mod provider_setup;
pub(crate) mod quick_ask;
mod rating;
#[cfg(test)]
mod redraw_tests;
pub mod rich_blocks;
mod settings;
pub mod sidebar;
pub mod startup_error;
mod system_theme;
pub mod thread;
pub mod titlebar;
mod toast;
mod tool_images;
pub mod tool_output_preview;
mod usage_chart;
mod voice;
mod web_search;

pub use sidebar::SidebarMetrics;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, VirtualListScrollHandle, v_flex};
use gpui_kit::{
    Action, App, AppContext as _, Context, Entity, FocusHandle, Focusable, Global, IntoElement,
    KeyDownEvent, KeyUpEvent, Keystroke, ListAlignment, ListOffset, ListState, Modifiers,
    ModifiersChangedEvent, ParentElement as _, Pixels, Render, ScrollHandle, ScrollStrategy,
    Styled as _, Subscription, Task, UniformListScrollHandle, WeakFocusHandle, Window, canvas, div,
    point, prelude::*, px,
};
use shale_core::mcp::{REDACTED_PLACEHOLDER, parse_scoped_tool_key, scoped_tool_key};
use shale_core::mcp_credentials::{
    credentials_kept_for_other_server, first_unresolved_arg, is_other_server,
    renumber_arg_placeholders, url_path_is_masked, without_saved_query,
};
use shale_core::shortcut::KeyCode;
use shale_core::{
    AppCommand, ArenaTarget, AssistantPreset, Attachment, AttachmentId, AttachmentKind,
    ComposerTarget, ConversationId, CoreEvent, DEFAULT_MCP_TOOL_TIMEOUT_SECS, ElicitationId,
    ExternalAppKind, Folder, FolderId, MAX_ARENA_COLUMNS, MAX_MCP_TOOL_TIMEOUT_SECS,
    MIN_MCP_TOOL_TIMEOUT_SECS, McpServerConfig, McpTransport, MentionCategory, Message, MessageId,
    ModelParams, NotificationLevel, PresetId, PresetInstance, PromptBuiltinContext, PromptCategory,
    PromptImportMode, PromptTemplate, PromptVariable, ProviderChoiceError, ProviderConfig,
    ProviderId, ProviderKind, ProviderPrice, ReasoningEffort, RenderedPrompt, SavePermission,
    SecretKey, ShaleThemeTokens, ThemeAppearance, ToolApprovalState, ToolCallId, UiLocale,
    builtin_presets, decode_base64_utf8, encode_base64, is_portal_document, parse_mention_trigger,
    parse_slash_invocation, strip_mention_trigger,
};

use self::approval_keys::{ApprovalKeyGuard, platform_reports_repeat};
pub use self::approval_keys::{KeyRepeatProbe, set_key_repeat_probe};
use self::composer_paste::{
    ImagePastePlan, MAX_IMAGE_PASTE_BYTES, PasteContent, choose_paste_content, plan_image_paste,
    transcode_to_png,
};
use self::lazy_inputs::{McpEditorInputs, PresetEditorInputs, PromptEditorInputs};
use self::mcp_context::{ActivePromptVarFill, FillField, FillSource};
use crate::actions::{
    ApprovePendingTool, AttachFile, CompactActiveBranch, CopyActiveArtifact, CycleArtifactViewMode,
    CyclePaneNext, CyclePanePrev, DenyPendingTool, DismissOverlay, EditAndBranch, FocusSearch,
    NewChat, NewWindow, NextArtifactVersion, NextDiffHunk, OpenCommandPalette, OpenGlobalSearch,
    OpenSettings, PasteRaw, PrevArtifactVersion, PrevDiffHunk, RegenerateConversationTitle,
    SelectPreset1, SelectPreset2, SelectPreset3, SelectPreset4, SelectPreset5, SelectPreset6,
    SelectPreset7, SelectPreset8, SelectPreset9, SendPrompt, StopGeneration, ToggleArenaMode,
    ToggleArtifactPane, ToggleContextBudget, ToggleDictation, ToggleInspector,
    ToggleKeyboardCheatSheet, TogglePerfChip, ToggleQuickAsk, ToggleSidebar,
    ToggleSystemPromptEditor, ToggleTheme, ZoomIn, ZoomOut, ZoomReset,
};
use crate::bench_probe::{
    NativeLatencyBenchConfig, NativeLatencyCompleteCallback, NativeLatencyProbe,
};
use crate::i18n::Translate as _;
use crate::model_picker::ModelPickerMatches;
use crate::provider_routing::{NOTHING_CHANGED, NOTHING_SAVED, NOTHING_SENT};
use crate::selection::AnswerSource;
use crate::state::{
    AppMode, CommandCallback, ComposerMcpStatus, FrameTimingTracker, InChatFindField,
    InChatFindMatch, McpBlankValue, McpSecretsForm, MentionEntry, ModelPickerOption,
    ModelPickerTarget, ModelSelection, PaidAction, PendingSend, ProviderPreset, QuickAskPaidAction,
    QuickAskState, SendMode, SettingsTab, ShaleUiState, SidebarFocusTarget, SlashMenuItem,
};
use crate::status::AnnouncedAction;
use crate::theme::{
    ShalePalette, UiFontScale, apply_shale_theme_with_typography, apply_typography_settings,
    builtin_all_themes, is_high_contrast_theme_name, is_shale_theme_applied, platform_shortcut,
    system_appearance_is_dark,
};
use crate::views::a11y::AccessRole;

pub use rating::save_open_rating_notes;

/// Callback invoked when the user requests opening a new independent workspace window
/// (optionally focused on a specific conversation).
pub type NewWindowCallback = Arc<dyn Fn(Option<ConversationId>) + Send + Sync>;

/// Callback invoked whenever a window's live-RSS indicator visibility changes
/// (`true` when the window is focused, visible, wide enough for the titlebar perf chip,
/// and the performance chip is enabled; `false` otherwise or when dropped).
pub type RssVisibilityCallback = Arc<dyn Fn(bool) + Send + Sync>;

/// Smallest width and height of a pointer target (WCAG 2.2, 2.5.8 Target Size).
///
/// `Button::xsmall()` icon buttons are only 17.5px wide at the app's 14px rem size, so icon-only
/// actions set this as their minimum width and height. The icon itself keeps its size.
pub(crate) const MIN_POINTER_TARGET: gpui_kit::Pixels = px(24.);

/// Help shown next to the Reasoning level in the Inspector and the preset editor.
pub(crate) const REASONING_LEVEL_HINT: &str = "How much a model that can reason should think before it answers. With Off, Shale does not ask for reasoning, but some models reason anyway.";

/// Frames without a redraw after which the perf chip's frame sampler stops. Long enough to
/// bridge the gaps between the updates of a streaming reply on a 120 Hz display.
const FRAME_SAMPLER_SETTLE_FRAMES: u32 = 12;

/// Pause in typing after which an edited system prompt or token limit is saved.
const PREFERENCE_SAVE_DELAY: Duration = Duration::from_millis(400);

/// Where the Top-p slider rests while no top-p is sent. A top-p of 1 filters nothing either.
const TOP_P_SLIDER_WHEN_OFF: f32 = 1.0;

/// Reads a max tokens field: `Some(None)` when blank, `None` unless it is a positive integer.
fn parse_max_tokens(text: &str) -> Option<Option<u32>> {
    let text = text.trim();
    if text.is_empty() {
        return Some(None);
    }
    text.parse().ok().filter(|limit| *limit > 0).map(Some)
}

/// Returns a persistent, keyed [`FocusHandle`] for custom interactive controls so they participate
/// in Tab focus traversal and keyboard activation (`Enter` / `Space`).
///
/// The tab stop is set on the handle itself. GPUI builds the Tab order from the tracked handle, and
/// ignores an element's own `.tab_index(..)` / `.tab_stop(..)` once `.track_focus(..)` is used.
pub(crate) fn keyed_focus_handle(
    id: impl Into<gpui_kit::ElementId>,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) -> FocusHandle {
    window
        .use_keyed_state(id.into(), cx, |_, cx| {
            cx.focus_handle().tab_index(0).tab_stop(true)
        })
        .read(cx)
        .clone()
}

/// Maps an arrow key to a step through a one-dimensional group of controls: `-1` for Up/Left, `1`
/// for Down/Right. Returns `None` for any other key and when a modifier is held.
pub(crate) fn arrow_key_step(event: &KeyDownEvent) -> Option<isize> {
    let keystroke = &event.keystroke;
    if keystroke.modifiers.modified() {
        return None;
    }
    match keystroke.key.as_str() {
        "up" | "left" => Some(-1),
        "down" | "right" => Some(1),
        _ => None,
    }
}

/// Index reached from `current` by `step`, wrapping at both ends of a group of `len` controls.
pub(crate) fn wrapping_step(current: usize, step: isize, len: usize) -> usize {
    (current as isize + step).rem_euclid(len.max(1) as isize) as usize
}

/// Selected transport mode in the `Settings → MCP Servers` add/edit form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpFormTransport {
    /// Local child process speaking MCP over stdio.
    #[default]
    Stdio,
    /// Remote or local HTTP / SSE MCP server.
    Http,
}

/// A single key + masked-value secret row in the `Settings → MCP Servers` add/edit form.
pub(crate) struct McpSecretRowInput {
    pub(crate) key_input: Entity<InputState>,
    pub(crate) value_input: Entity<InputState>,
    /// Key under which the row was loaded from a saved server, or `None` for a
    /// row added in the form.
    pub(crate) saved_key: Option<String>,
    /// Keeps the value placeholder in step with the name in `key_input`.
    _key_changes: Subscription,
}

/// Tracks when the virtualized sidebar [`ListState`] needs a structural reset, count splice, or height remeasure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SidebarListSyncKey {
    pub(crate) cache_rebuilds: u64,
    pub(crate) row_count: usize,
    pub(crate) search_query: String,
    pub(crate) compact_density: bool,
    pub(crate) ui_font_scale_milli: u32,
    pub(crate) active_thread_menu_id: Option<ConversationId>,
    pub(crate) renaming_conversation_id: Option<ConversationId>,
    pub(crate) renaming_folder_id: Option<FolderId>,
}

/// Tracks which artifact revision the Artifact Pane code scroll positions belong to,
/// so switching artifacts or revisions resets the code viewer back to line 1 without
/// disturbing scroll position during live streaming updates to the same revision.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ArtifactCodeScrollKey {
    pub(crate) artifact_id: Option<String>,
    pub(crate) message_id: Option<MessageId>,
    pub(crate) version: usize,
}

/// What sending a composer line that may be `/command text` should do.
enum SlashSubmission {
    /// The line names no template: send it as typed.
    AsTyped,
    /// Send `text`, the filled-in template of `command`.
    Expanded { command: String, text: String },
    /// Nothing to send yet: the template went to the composer or its fields need the user.
    Handled,
}

/// The Shale window that was active most recently. It stays set while another application is in
/// front, when the platform reports no active window.
struct LastActiveWindow(gpui_kit::WindowId);

impl Global for LastActiveWindow {}

/// Picks the field of `asked` that takes the text of a `/command text` line: the first one
/// without a default, or else the first one.
fn argument_field(asked: &[PromptVariable]) -> Option<&PromptVariable> {
    asked
        .iter()
        .filter(|v| v.default_value.is_none())
        // The template's own fields come before built-ins that happen to have no value.
        .min_by_key(|v| v.is_builtin)
        .or(asked.first())
}

/// Picks the field that takes the text of a `/command text` line. `asked` are the variables that
/// need the user when the clipboard has text, so that the choice does not depend on the clipboard
/// and [`ShaleRootView::template_draft_hint`] can name it.
fn typed_text_field(template: &PromptTemplate, asked: &[PromptVariable]) -> Option<PromptVariable> {
    argument_field(asked).cloned().or_else(|| {
        let mut variables = template.variables().into_iter();
        variables.find(|v| v.name == "clipboard")
    })
}

fn uses_clipboard(template: &PromptTemplate) -> bool {
    template.variables().iter().any(|v| v.name == "clipboard")
}

/// Puts a default value on one line and cuts it to a length that fits the composer hint.
fn shorten_for_hint(value: &str) -> String {
    const MAX_CHARS: usize = 40;
    let line = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= MAX_CHARS {
        return line;
    }
    let start: String = line.chars().take(MAX_CHARS).collect();
    format!("{}…", start.trim_end())
}

/// A Quick Ask or Arena reply to store with its prompt in a new conversation.
struct PromotedAnswer {
    text: String,
    status: shale_core::MessageStatus,
    usage: Option<shale_core::TokenUsage>,
    latency: Option<shale_core::ResponseLatency>,
    pricing: Option<shale_core::ReplyPricing>,
}

/// Root application view mounted inside the main Shale window (or standalone Quick Ask window).
pub struct ShaleRootView {
    pub state: ShaleUiState,
    on_command: CommandCallback,
    on_new_window: Option<NewWindowCallback>,
    focus_handle: FocusHandle,
    quick_ask_previous_focus: Option<FocusHandle>,
    /// Focus-trap container of the delete confirmation dialog.
    delete_confirm_focus: FocusHandle,
    delete_confirm_cancel_focus: FocusHandle,
    delete_confirm_previous_focus: Option<FocusHandle>,
    /// Conversation that the standalone Quick Ask window is saving before it closes.
    standalone_save: Option<ConversationId>,
    /// That save, or the one of `promoting_quick_ask`, failed, so the answer on screen is the
    /// only copy and edits must not clear it.
    standalone_save_failed: bool,
    /// Quick Ask answer that the main window opens as a chat, kept until the engine confirms
    /// that it is saved.
    promoting_quick_ask: Option<(ConversationId, Box<QuickAskState>)>,
    /// Focus scope of the open dialog overlay (Command Palette, model picker, Global Search, or
    /// Keyboard Cheat-Sheet). At most one of them is open at a time, so they share one handle.
    pub(crate) dialog_overlay_focus: FocusHandle,
    /// Focus scope of the Quick Ask card. Separate from `dialog_overlay_focus` because a dialog
    /// overlay can be stacked on top of Quick Ask.
    pub(crate) quick_ask_focus: FocusHandle,
    /// Control that had focus before the open dialog overlay took it, with the workspace mode it
    /// belongs to. See [`Self::capture_dialog_overlay_origin`].
    dialog_overlay_origin: Option<(AppMode, FocusHandle)>,
    /// Artifact pane selector. Kept here so that Esc in its open list can return to it.
    pub(crate) artifact_selector_focus: FocusHandle,
    /// Palette entry the user moved to with the arrow keys, or `None` while the default applies.
    palette_choice: Option<overlays::PaletteAction>,
    /// The tool call that was waiting for approval when the Command Palette opened. Its approve and
    /// deny entries act on this call only.
    palette_opened_for_tool_call: Option<ToolCallId>,
    palette_scroll_handle: ScrollHandle,
    /// Selected child and height of the palette list when it last scrolled to the selection.
    palette_scrolled_to: Option<(Option<usize>, Pixels)>,
    pub(crate) sidebar_list_focus: FocusHandle,
    /// Focus of the action tray when the keyboard opens it, so that Tab goes on to its buttons.
    pub(crate) sidebar_tray_focus: FocusHandle,
    pub(crate) thread_focus: FocusHandle,
    pub(crate) inspector_focus: FocusHandle,
    pane_cycle_index: usize,
    pub(crate) sidebar_list_state: ListState,
    pub(crate) sidebar_list_sync_key: SidebarListSyncKey,
    pub(crate) branch_map_scroll: UniformListScrollHandle,
    /// Leaf (and row density) the branch map was last scrolled to; see `sync_branch_map_scroll`.
    pub(crate) branch_map_scroll_anchor: Cell<Option<(MessageId, bool)>>,
    pub(crate) model_picker_scroll: VirtualListScrollHandle,
    pub(crate) model_picker_mark: overlays::ModelPickerMark,
    pub(crate) model_picker_row_sizes: Option<overlays::ModelPickerRowSizes>,
    pub(crate) artifact_code_focus: FocusHandle,
    pub(crate) artifact_code_scroll_handle: UniformListScrollHandle,
    /// Scroll state of the Code view for text and Markdown, whose lines wrap.
    pub(crate) artifact_text_list_state: ListState,
    pub(crate) artifact_code_scroll_key: ArtifactCodeScrollKey,
    pub(crate) artifact_code_layout_cache: RefCell<artifact_pane::ArtifactCodeLayoutCache>,
    pub(crate) scroller: Entity<MessageScrollerState>,
    /// Zoom at which the rows of [`Self::scroller`] were last measured.
    pub(crate) measured_message_zoom: UiFontScale,
    pub(crate) arena_scroll_handles: Vec<ScrollHandle>,
    pub(crate) settings_scroll_handle: ScrollHandle,
    /// Provider card that Settings should scroll to once it has been laid out.
    pub(crate) pending_provider_reveal: Option<ProviderId>,
    pub(crate) arena_track_scroll_handle: ScrollHandle,
    arena_last_offsets: Vec<f32>,
    /// Focus seen by the last Arena render, used to notice when the keyboard moves it.
    arena_last_focused: RefCell<Option<WeakFocusHandle>>,
    arena_sync_in_progress: bool,
    pub(crate) arena_entrance_generation: u64,
    pub(crate) sidebar_search_input: Entity<InputState>,
    pub(crate) new_folder_input: Option<Entity<InputState>>,
    pub(crate) rename_input: Option<Entity<InputState>>,
    pub(crate) rating_note_input: Entity<InputState>,
    /// Contains the note field and its buttons, to notice when the focus leaves them.
    pub(crate) rating_note_focus: FocusHandle,
    /// The open note as it was loaded or last sent to be stored.
    pub(crate) saved_rating_note: Option<String>,
    pub(crate) composer_input: Entity<TextareaState>,
    drafts: composer_drafts::ComposerDrafts,
    /// Whether the composer held a draft at any time since the last modifier key change. See
    /// [`Self::approval_shortcut_applies`].
    composer_had_draft_since_modifier_change: bool,
    /// Whether the last modifier change that this window heard had the shortcut modifier down.
    shortcut_modifier_seen_down: bool,
    /// Focus target for the parts of the composer that are not focusable themselves, so that
    /// clicking one does not count as leaving the composer.
    pub(crate) composer_area_focus: FocusHandle,
    /// Whether the approval card shows its shortcut hints. See
    /// [`Self::schedule_approval_hint_sync`].
    pub(crate) approval_hints_visible: bool,
    pub(crate) active_prompt_vars: Option<ActivePromptVarFill>,
    /// Composer text that is sent as it stands, even when it starts with a template command:
    /// a filled-in template, which may start with clipboard text, or a line that the user kept
    /// as text with `Esc`.
    plain_text_draft: Option<String>,
    /// MCP replies that arrived while the user was composing a character with an
    /// input method; applied when the composition ends.
    pub(crate) held_mcp_replies: Vec<CoreEvent>,
    pub(crate) arena_composer_input: Option<Entity<TextareaState>>,
    /// Composer text put there by reopening a run, as opposed to typed by the user.
    pub(crate) arena_restored_prompt: Option<String>,
    pub(crate) arena_param_form: Option<arena_params::ArenaParamForm>,
    pub(crate) quick_ask_input: Option<Entity<InputState>>,
    pub(crate) palette_input: Option<Entity<InputState>>,
    /// Model rows of the Command Palette, built on first use after it opens. Dropped when it
    /// opens or closes, when the models or providers change, and by [`Self::state_mut`].
    palette_model_rows: std::cell::OnceCell<Vec<overlays::PaletteModelRow>>,
    pub(crate) model_picker_input: Option<Entity<InputState>>,
    pub(crate) global_search_input: Option<Entity<InputState>>,
    pub(crate) in_chat_find_input: Option<Entity<InputState>>,
    pub(crate) zed_theme_input: Option<Entity<TextareaState>>,
    pub(crate) max_tokens_input: Option<Entity<InputState>>,
    pub(crate) inspector_system_prompt_input: Option<Entity<TextareaState>>,
    pub(crate) folder_instructions_input: Option<Entity<TextareaState>>,
    pub(crate) temp_slider: Entity<SliderState>,
    pub(crate) top_p_slider: Entity<SliderState>,
    pub(crate) provider_key_inputs: HashMap<ProviderId, Entity<InputState>>,
    pub(crate) provider_url_inputs: HashMap<ProviderId, Entity<InputState>>,
    /// Input and output price per million tokens, for cards whose cost the user can set.
    pub(crate) provider_price_inputs: HashMap<ProviderId, [Entity<InputState>; 2]>,
    pub(crate) knowledge_folder_input: Option<Entity<InputState>>,
    pub(crate) knowledge_embed_endpoint_input: Option<Entity<InputState>>,
    pub(crate) knowledge_embed_model_input: Option<Entity<InputState>>,
    /// Created when Settings → General is opened.
    pub(crate) voice_inputs: Option<voice::VoiceInputs>,
    pub(crate) web_search_url_input: Option<Entity<InputState>>,
    pub(crate) web_search_key_input: Option<Entity<InputState>>,
    pub(crate) import_path_input: Option<Entity<InputState>>,
    pub(crate) external_config_path_input: Option<Entity<InputState>>,
    pub(crate) export_path_input: Option<Entity<InputState>>,
    pub(crate) monthly_budget_input: Option<Entity<InputState>>,
    pub(crate) sync_folder_input: Option<Entity<InputState>>,
    pub(crate) sync_passphrase_input: Option<Entity<InputState>>,
    /// The save panel destination that `export_path_input` currently shows.
    ///
    /// The panel's replace confirmation covers one export of one conversation only, so this is
    /// dropped once it is used or another conversation becomes active.
    picked_export: Option<PickedExport>,
    /// The latest click on an export button, used to ignore repeated clicks.
    last_export_click: Option<ExportClick>,
    /// Counts the save dialogs of this window, so that a late answer about an earlier choice is
    /// not used for the current one.
    last_save_request: u64,
    /// Questions about replacing a file that wait for an answer. The first one is on screen.
    /// They are asked one by one, because GPUI's own prompt, used where the system has none,
    /// drops the previous question when another one opens.
    export_questions: std::collections::VecDeque<ExportQuestion>,
    library_panel: library::LibraryPanel,
    pub(crate) editing_preset_id: Option<PresetId>,
    pub(crate) preset_editor_inputs: Option<PresetEditorInputs>,
    pub(crate) preset_editor_hotkey_slot: Option<u8>,
    pub(crate) preset_editor_provider: Option<ProviderKind>,
    pub(crate) preset_editor_instance: Option<PresetInstance>,
    pub(crate) preset_editor_reasoning_effort: Option<ReasoningEffort>,
    pub(crate) preset_editor_tools_enabled: bool,
    pub(crate) preset_editor_mcp_servers: Vec<String>,
    pub(crate) editing_prompt_id: Option<String>,
    pub(crate) prompt_editor_inputs: Option<PromptEditorInputs>,
    pub(crate) prompt_editor_category: PromptCategory,
    pub(crate) mcp_editor_inputs: Option<McpEditorInputs>,
    pub(crate) mcp_secret_rows: Vec<McpSecretRowInput>,
    pub(crate) mcp_form_transport: McpFormTransport,
    pub(crate) editing_mcp_server_id: Option<String>,
    /// Unsent answers to MCP requests for user input.
    elicitation_drafts: HashMap<ElicitationId, elicitation::ElicitationDraft>,
    /// The MCP request on screen. It stays until it is answered or withdrawn.
    shown_elicitation: Option<answer_guard::ShownElicitation>,
    /// Number of requests shown so far, to announce equal ones separately.
    elicitations_shown: u64,
    elicitation_focus: FocusHandle,
    /// Holds the focus after the last MCP request ended under it.
    ended_elicitation_focus: FocusHandle,
    /// Runs while no key may act from there, see `take_key_after_elicitation`.
    ended_elicitation_timer: Option<gpui_kit::Task<()>>,
    /// Last argument previews, so a frame does not rebuild a 256 KiB payload.
    approval_preview_cache: RefCell<approval_args::ApprovalPreviewCache>,
    /// Bounded cache of capped tool-output previews (`SharedString` / `Arc<str>`),
    /// avoiding multi-KB clones on collapsed or repeated expanded frames.
    tool_output_preview_cache: RefCell<tool_output_preview::ToolOutputPreviewCache>,
    /// Decoded images returned by MCP tools, bounded by total pixels.
    tool_image_cache: RefCell<tool_images::ToolImageCache>,
    /// Bounded cache of memoized Arena Myers diffs and aligned row counts.
    arena_diff_cache: RefCell<arena::ArenaDiffCache>,
    /// Bounded cache of decoded composer attachment preview snippets (`SharedString`).
    composer_attachment_preview_cache: RefCell<composer::ComposerAttachmentPreviewCache>,
    /// Bounded cache of decoded model-generated images.
    generated_image_cache: RefCell<generated_image::GeneratedImageCache>,
    /// Draft text and token estimates shared by the composer and the Inspector. Updated at the
    /// start of every render in Chat mode.
    composer_turn: composer_turn::ComposerTurn,
    /// Bounded cache of decoded attachment pictures and attachment token estimates.
    attachment_cache: RefCell<attachments::AttachmentCache>,
    /// Whether another branch holds versions of the artifact in the pane, and for what.
    other_branch_versions: Option<(artifact_pane::OtherBranchKey, bool)>,
    /// Focus handle of the attachment chip that opened the current preview, so closing the preview
    /// from the keyboard can return focus to it.
    attachment_preview_opener: Option<FocusHandle>,
    /// Rows of the composer's text field that fit into the chat column.
    composer_fit: Rc<composer::ComposerFitState>,
    /// Rolling GPUI frame-interval tracker driving the titlebar perf chip when enabled.
    frame_timing: FrameTimingTracker,
    /// Whether an `on_next_frame` sampling chain is currently active.
    frame_sampler_scheduled: bool,
    /// Frames sampled since the view was last drawn for a reason other than the chip.
    frame_sampler_idle_frames: u32,
    /// Whether the next render was requested by the sampler to update the chip itself.
    frame_sampler_redraw: bool,
    /// Number of times this view was rendered.
    #[cfg(test)]
    render_count: usize,
    /// Monotonic generation token that invalidates stale in-flight `on_next_frame` callbacks.
    frame_sampler_generation: u64,
    /// Active GPUI timer driving toast auto-dismiss countdowns (idle when no toasts expire).
    toast_timer_task: Option<Task<()>>,
    /// "Copy plain" of a long reply that is still being converted. A newer copy replaces it.
    plain_copy_task: Option<Task<()>>,
    /// Sends edited preferences after a pause in typing; replaced by each further edit.
    preference_save_task: Option<Task<()>>,
    /// Stored token limit from before the Max tokens edit in progress, from its first valid
    /// change until the text becomes invalid or the edit ends.
    max_tokens_before_edit: Option<Option<u32>>,
    /// Pending refresh at the next local midnight. Replacing it cancels the previous one.
    sidebar_day_timer: Option<Task<()>>,
    /// Running background parse of a pasted Zed theme.
    zed_theme_import_task: Option<Task<()>>,
    /// Focus handles of the toasts' buttons, keyed by toast id so focus stays with its toast when
    /// the stack reorders.
    toast_focus_handles: Vec<toast::ToastFocusHandles>,
    /// Lets the toast timer read keyboard focus, which lives on the window.
    window_handle: gpui_kit::AnyWindowHandle,
    notification_history_scroll: ScrollHandle,
    /// Host callback notified whenever live RSS telemetry visibility changes on this window.
    on_rss_visibility_change: Option<RssVisibilityCallback>,
    /// Last reported live-RSS visibility state for this window (prevents duplicate callbacks).
    live_rss_visible: bool,
    /// Opt-in native-window latency and scroll frame-presentation probe (`None` in normal launches).
    pub(crate) latency_probe: Option<NativeLatencyProbe>,
    pub(crate) _subscriptions: Vec<Subscription>,
}

impl Drop for ShaleRootView {
    fn drop(&mut self) {
        self.cancel_dictation();
        if self.live_rss_visible {
            self.live_rss_visible = false;
            if let Some(cb) = &self.on_rss_visibility_change {
                cb(false);
            }
        }
        // Reaches the engine only while another window keeps it running. When Shale quits,
        // the app collects `unconfirmed_preferences` before it stops the engine.
        self.send_preference_changes();
        if self.state.quick_ask.is_streaming || self.state.quick_ask.active_request_id.is_some() {
            let request_id = self.state.quick_ask.active_request_id.take();
            self.state.quick_ask.is_streaming = false;
            (self.on_command)(AppCommand::CancelQuickAsk {
                window_id: self.state.window_id,
                request_id,
            });
        }
    }
}

impl ShaleRootView {
    /// Creates a new root view with default empty state and a no-op command sink.
    #[must_use]
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_state(ShaleUiState::default(), Arc::new(|_| {}), window, cx)
    }

    /// Creates a root view wired to initial [`ShaleUiState`] and an [`AppCommand`] callback.
    #[must_use]
    pub fn with_state(
        mut state: ShaleUiState,
        on_command: CommandCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        state.system_is_dark = state
            .reported_system_is_dark
            .unwrap_or_else(|| system_appearance_is_dark(window.appearance()));
        state.sync_theme_with_system();
        // The language is app-wide. A new window takes over the active one before its
        // preferences arrive, and never sets it.
        if let Some(language) = crate::i18n::active_language(cx) {
            state.language = language;
            state.language_at_start = language;
        }

        // Theme, typography and focus rings are app-wide, so a secondary window built from
        // default state must not touch them before its preferences arrive.
        if !state.inherit_global_theme {
            let theme = state.effective_theme();
            if !is_shale_theme_applied(
                &theme.name,
                theme.appearance == ThemeAppearance::Dark,
                state.ui_font_scale,
                state.prose_size_px,
                state.code_size_px,
                cx,
            ) {
                apply_shale_theme_with_typography(
                    &theme,
                    state.ui_font_scale,
                    state.prose_size_px,
                    state.code_size_px,
                    cx,
                );
            }
            crate::theme::set_always_visible_focus_rings_global(
                state.always_visible_focus_rings,
                cx,
            );
        }
        // Before the inputs exist, because they do not hear of a change made in this function.
        crate::theme::sync_caret_blink(window, cx);

        let focus_handle = cx.focus_handle();
        let sidebar_list_focus = cx.focus_handle();
        let thread_focus = cx.focus_handle();
        let inspector_focus = cx.focus_handle();
        let initial_rows = state.active_message_count();
        let scroller = cx.new(|cx| {
            MessageScrollerState::new(initial_rows, cx).with_uniform_item_height(px(88.))
        });
        let arena_scroll_handles: Vec<ScrollHandle> = (0..MAX_ARENA_COLUMNS)
            .map(|_| ScrollHandle::new())
            .collect();
        let arena_track_scroll_handle = ScrollHandle::new();
        let arena_last_offsets = vec![0.0; MAX_ARENA_COLUMNS];

        let sidebar_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(state.language.t("placeholder-search"))
                .clean_on_escape()
        });

        let enter_sends = state.send_mode == SendMode::EnterSends;
        let composer_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(state.language.t("placeholder-composer"))
                .auto_grow(1, composer::COMPOSER_FIELD_MAX_ROWS)
                .soft_wrap(true)
                .submit_on_enter(enter_sends)
        });

        let temp_default = state.model_params.temperature.unwrap_or(0.7);
        let temp_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(2.0)
                .step(0.05)
                .default_value(temp_default)
        });

        let top_p_default = state.model_params.top_p.unwrap_or(TOP_P_SLIDER_WHEN_OFF);
        let top_p_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.01)
                .default_value(top_p_default)
        });

        let mut subscriptions = Vec::with_capacity(8);

        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            this.state.window_inactive = !window.is_window_active();
            if !this.state.window_inactive {
                cx.set_global(LastActiveWindow(this.window_handle.window_id()));
            }
            crate::theme::sync_caret_blink(window, cx);
            this.ensure_toast_timer(cx);
        }));

        // A recording ends with its window. `Drop` alone is too late: the event
        // bridge holds this view until its next event or tick.
        let this_window = window.window_handle().window_id();
        let this_view = cx.weak_entity();
        subscriptions.push(cx.on_window_closed(move |cx, closed_window| {
            if closed_window == this_window {
                let _ = this_view.update(cx, |this, _| this.cancel_dictation());
            }
        }));

        // Rating note Enter-to-save
        let rating_note_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("What was good or bad? (optional)"));
        subscriptions.push(cx.subscribe_in(
            &rating_note_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.save_rating_note(window, cx);
                }
            },
        ));

        // Text in the note field is saved when the focus leaves it, also because its row
        // or the whole window goes away. Quitting is covered by `save_open_rating_notes`.
        let rating_note_focus = cx.focus_handle();
        subscriptions.push(
            cx.on_focus_out(&rating_note_focus, window, |this, _, window, cx| {
                this.save_rating_draft(cx);
                this.close_hidden_rating_note(window, cx);
            }),
        );
        let own_window = window.window_handle().window_id();
        let weak_view = cx.weak_entity();
        subscriptions.push(cx.on_window_closed(move |cx, closed_window| {
            if closed_window == own_window {
                let _ = weak_view.update(cx, |this, cx| this.save_rating_draft(cx));
            }
        }));

        // Sidebar filter sync
        subscriptions.push(cx.subscribe_in(
            &sidebar_search_input,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = state.read(cx).value().to_string();
                    this.state.set_sidebar_search_query(query);
                    cx.notify();
                }
            },
        ));

        // Main composer live token count, slash/mention picker triggers, and SendMode-aware Enter
        subscriptions.push(cx.subscribe_in(
            &composer_input,
            window,
            |this, input_state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.schedule_composer_draft_save(cx);
                    let (val, cursor) = {
                        let input = input_state.read(cx);
                        (input.value(), input.cursor())
                    };
                    this.drop_draft_model_if_composer_empty(cx);
                    // The composer holds text now, or held some until this edit.
                    this.composer_had_draft_since_modifier_change = true;
                    let matches = this.state.filtered_slash_menu_items(&val);
                    // An inserted prompt that is only a command, such as `/clear`, stays text.
                    this.state.slash_menu_open =
                        !matches.is_empty() && this.plain_text_draft.as_deref() != Some(val.trim());
                    // Typing re-sorts the list. A selection kept by position could
                    // point at a server prompt after a command was typed in full.
                    this.state.slash_menu_selected = 0;
                    this.state.slash_menu_navigated = false;
                    if this.state.slash_menu_open {
                        this.state.mention_menu_open = false;
                        this.state.mention_trigger = None;
                        this.state.mention_selected = 0;
                        this.state.knowledge_preview_hits.clear();
                    } else {
                        this.sync_mention_trigger(&val, cursor, cx);
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { secondary, shift } => {
                    if this.state.slash_menu_open {
                        let draft = input_state.read(cx).value();
                        if this.state.slash_menu_enter_applies(&draft) {
                            this.apply_selected_slash_command(window, cx);
                            return;
                        }
                        this.state.slash_menu_open = false;
                    }
                    if this.state.mention_menu_open {
                        this.apply_selected_mention(window, cx);
                        return;
                    }
                    // Cmd/Ctrl+Enter also runs the `SendPrompt` action, which has already sent the
                    // composer. Sending here as well would post the draft that comes back when
                    // an edit is submitted.
                    let should_send =
                        this.state.send_mode == SendMode::EnterSends && !*secondary && !*shift;
                    if should_send {
                        this.submit_composer(window, cx);
                    }
                }
                _ => {}
            },
        ));

        // A composition can end without a change event, so watch every update.
        subscriptions.push(
            cx.observe_in(&composer_input, window, |this, _, window, cx| {
                this.apply_held_mcp_replies(window, cx);
            }),
        );

        // Temperature slider sync & persist on release
        subscriptions.push(cx.subscribe(
            &temp_slider,
            |this, _, event: &SliderEvent, cx| match event {
                SliderEvent::Change(val) => {
                    this.state
                        .change_preference(shale_core::PreferenceChange::Temperature(Some(
                            val.end(),
                        )));
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    this.change_preference(
                        shale_core::PreferenceChange::Temperature(Some(val.end())),
                        cx,
                    );
                }
            },
        ));

        // Top-p slider sync & persist on release
        subscriptions.push(
            cx.subscribe(
                &top_p_slider,
                |this, _, event: &SliderEvent, cx| match event {
                    SliderEvent::Change(val) => {
                        this.state
                            .change_preference(shale_core::PreferenceChange::TopP(Some(val.end())));
                        cx.notify();
                    }
                    SliderEvent::Release(val) => {
                        this.change_preference(
                            shale_core::PreferenceChange::TopP(Some(val.end())),
                            cx,
                        );
                    }
                },
            ),
        );

        // Interceptors see every key press before any handler, including presses that a text input
        // or an overlay consumes. This one comes first, because the next one asks the guard.
        let root_view = cx.weak_entity();
        let root_window = window.window_handle();
        subscriptions.push(cx.intercept_keystrokes(move |event, window, cx| {
            if window.window_handle() == root_window {
                let _ = root_view.update(cx, |this, cx| {
                    this.track_approval_key_press(&event.keystroke, cx);
                    this.track_answer_key(&event.keystroke, window, cx);
                });
            }
        }));

        // Intercept Up/Down/Tab/Enter/Esc before Textarea keybindings whenever the Slash Command picker is open,
        // and the paging keys, which the model picker's own Input would otherwise consume.
        let weak_self = cx.weak_entity();
        subscriptions.push(cx.intercept_keystrokes(move |event, window, cx| {
            // GPUI also calls the interceptors after the one that stopped the key.
            if ApprovalKeyGuard::current(cx).press_is_swallowed() {
                return;
            }
            let ks = &event.keystroke;
            let no_mods = !ks.modifiers.control && !ks.modifiers.platform && !ks.modifiers.alt;
            if !no_mods {
                return;
            }
            let key = ks.key.as_str();
            if !matches!(
                key,
                "down" | "up" | "tab" | "enter" | "escape" | "home" | "end" | "pageup" | "pagedown"
            ) {
                return;
            }
            let shift = ks.modifiers.shift;
            let _ = weak_self.update(cx, |this, cx| {
                if !shift && this.page_model_picker_selection(key, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                if this.is_prompt_var_input_focused(window, cx) {
                    if this.state.mode == AppMode::Chat && !this.has_modal_overlay_open() {
                        match key {
                            "tab" => {
                                this.cycle_prompt_var_focus(shift, window, cx);
                                cx.stop_propagation();
                            }
                            "down" | "up" if !shift => {
                                let delta = if key == "down" { 1 } else { -1 };
                                if this.move_fill_suggestion(delta, cx) {
                                    cx.stop_propagation();
                                }
                            }
                            "enter" if !shift => {
                                if this.accept_selected_fill_suggestion(window, cx) {
                                    // Holding the key must not go on to submit the form.
                                    ApprovalKeyGuard::update(
                                        cx,
                                        ApprovalKeyGuard::ignore_enter_until_release,
                                    );
                                } else {
                                    this.commit_prompt_var_fill(window, cx);
                                }
                                cx.stop_propagation();
                            }
                            "escape" => {
                                this.cancel_prompt_var_fill(window, cx);
                                cx.stop_propagation();
                            }
                            _ => {}
                        }
                    }
                    return;
                }
                if !shift && this.state.slash_menu_open {
                    match key {
                        "down" => {
                            this.move_slash_selection(1, cx);
                            cx.stop_propagation();
                        }
                        "up" => {
                            this.move_slash_selection(-1, cx);
                            cx.stop_propagation();
                        }
                        // Enter then reaches the composer, which sends the text as typed.
                        "enter"
                            if !this.state.slash_menu_enter_applies(
                                &this.composer_input.read(cx).value(),
                            ) => {}
                        "tab" | "enter" => {
                            this.apply_selected_slash_command(window, cx);
                            cx.stop_propagation();
                        }
                        "escape" => {
                            this.state.slash_menu_open = false;
                            this.state.slash_menu_selected = 0;
                            this.keep_draft_as_text(cx);
                            cx.stop_propagation();
                        }
                        _ => {}
                    }
                    return;
                }
                if shift {
                    return;
                }
                if this.state.mention_menu_open {
                    match key {
                        "down" => {
                            this.move_mention_selection(1, cx);
                            cx.stop_propagation();
                        }
                        "up" => {
                            this.move_mention_selection(-1, cx);
                            cx.stop_propagation();
                        }
                        "tab" | "enter" => {
                            this.apply_selected_mention(window, cx);
                            cx.stop_propagation();
                        }
                        "escape" => {
                            this.state.mention_menu_open = false;
                            this.state.mention_trigger = None;
                            this.state.mention_selected = 0;
                            cx.stop_propagation();
                            cx.notify();
                        }
                        _ => {}
                    }
                    return;
                }
                if key == "escape"
                    && this.state.mode == AppMode::Chat
                    && !this.state.pending_over_budget_confirm
                {
                    let composer = this.composer_input.read(cx);
                    if composer.focus_handle(cx).is_focused(window)
                        && this.template_draft_hint(&composer.value()).is_some()
                    {
                        this.keep_draft_as_text(cx);
                        cx.stop_propagation();
                    }
                }
            });
        }));

        // Re-evaluate responsive layout (e.g. inspector auto-collapse) and live-RSS visibility
        // whenever the window resizes.
        subscriptions.push(cx.observe_window_bounds(window, |this, window, cx| {
            let vw: f32 = window.viewport_size().width.into();
            this.state.sync_responsive_inspector_for_width(vw);
            this.sync_live_rss_visibility(window);
            this.sync_frame_sampler(window, cx);
            cx.notify();
        }));

        // Pause both live readouts of the performance chip (RSS and frame rate) when the
        // window loses OS focus or is minimized/hidden, and resume them when it returns.
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            this.sync_live_rss_visibility(window);
            this.sync_frame_sampler(window, cx);
        }));
        // When the focused control leaves the element tree, GPUI dispatches keys to the window root,
        // above this view, so neither shortcuts nor Esc would work. Fall back to a live handle.
        subscriptions.push(cx.on_focus_lost(window, |this, window, cx| {
            let fallback = if this.state.pending_delete.is_some() {
                this.delete_confirm_cancel_focus.clone()
            } else if this.is_dialog_overlay_open() {
                this.dialog_overlay_focus.clone()
            } else if this.state.quick_ask_open {
                this.quick_ask_focus.clone()
            } else {
                this.focus_handle.clone()
            };
            fallback.focus(window, cx);
            // GPUI does not redraw for focus moved by a focus-lost listener.
            window.defer(cx, |window, _| window.refresh());
        }));
        subscriptions.push(cx.observe_window_visibility(
            window,
            |this, _visibility, window, cx| {
                this.sync_live_rss_visibility(window);
                this.sync_frame_sampler(window, cx);
            },
        ));

        // The modifier can be released while another application is active, which no Shale window
        // hears about.
        subscriptions.push(cx.observe_window_activation(window, |_, window, cx| {
            if !window.modifiers().secondary(cx) {
                ApprovalKeyGuard::update(cx, |guard| guard.set_modifier(false));
            }
        }));
        // The hints on the approval card depend on the guard, which any window can change.
        subscriptions.push(cx.observe_global::<ApprovalKeyGuard>(|this, cx| {
            if this.approval_hints_visible || this.state.has_active_pending_approval() {
                cx.notify();
            }
        }));

        // The timer below does not run while the computer sleeps, so waking checks the day again.
        let weak_view = cx.weak_entity();
        subscriptions.push(cx.on_system_wake(move |cx| {
            let _ = weak_view.update(cx, |view, cx| view.refresh_sidebar_day(cx));
        }));
        // No event reports a new time zone or a corrected clock. The user makes such a change in
        // another program, so coming back to this window is the moment to pick it up.
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.refresh_sidebar_day(cx);
            }
        }));

        // GPUI also calls this once for every window it opens. On Linux that call only repeats
        // the light default from before the portal's answer, which must not undo
        // `reported_system_is_dark`.
        let mut last_appearance = window.appearance();
        subscriptions.push(
            cx.observe_window_appearance(window, move |this, window, cx| {
                let appearance = window.appearance();
                if appearance != last_appearance {
                    last_appearance = appearance;
                    this.set_system_appearance(appearance, cx);
                }
            }),
        );
        #[cfg(any(target_os = "linux", target_os = "freebsd", test))]
        subscriptions.extend(primary_selection::publish_after_keystrokes(window, cx));

        focus_handle.focus(window, cx);

        let sidebar_list_state = ListState::new(0, ListAlignment::Top, px(240.));
        let artifact_code_focus = cx.focus_handle().tab_stop(true);
        let artifact_code_scroll_handle = UniformListScrollHandle::new();
        // Wrapped rows differ in height, so the scrollbar is right only once all are measured.
        // That happens when a file is opened or the pane width changes, not on every frame.
        let artifact_text_list_state =
            ListState::new(0, ListAlignment::Top, px(240.)).measure_all();
        let mut view = Self {
            state,
            on_command,
            on_new_window: None,
            focus_handle,
            quick_ask_previous_focus: None,
            delete_confirm_focus: cx.focus_handle(),
            delete_confirm_cancel_focus: cx.focus_handle(),
            delete_confirm_previous_focus: None,
            standalone_save: None,
            standalone_save_failed: false,
            promoting_quick_ask: None,
            dialog_overlay_focus: cx.focus_handle(),
            quick_ask_focus: cx.focus_handle(),
            dialog_overlay_origin: None,
            artifact_selector_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            palette_choice: None,
            palette_opened_for_tool_call: None,
            palette_scroll_handle: ScrollHandle::new(),
            palette_scrolled_to: None,
            sidebar_list_focus,
            sidebar_tray_focus: cx.focus_handle(),
            thread_focus,
            inspector_focus,
            pane_cycle_index: 0,
            sidebar_list_state,
            sidebar_list_sync_key: SidebarListSyncKey::default(),
            branch_map_scroll: UniformListScrollHandle::new(),
            branch_map_scroll_anchor: Cell::new(None),
            model_picker_scroll: VirtualListScrollHandle::new(),
            model_picker_mark: overlays::ModelPickerMark::Shown,
            model_picker_row_sizes: None,
            artifact_code_focus,
            artifact_code_scroll_handle,
            artifact_text_list_state,
            artifact_code_scroll_key: ArtifactCodeScrollKey::default(),
            artifact_code_layout_cache: RefCell::default(),
            scroller,
            measured_message_zoom: UiFontScale::from_app(cx),
            arena_scroll_handles,
            settings_scroll_handle: ScrollHandle::new(),
            pending_provider_reveal: None,
            arena_track_scroll_handle,
            arena_last_offsets,
            arena_last_focused: RefCell::default(),
            arena_sync_in_progress: false,
            arena_entrance_generation: 0,
            sidebar_search_input,
            new_folder_input: None,
            rename_input: None,
            rating_note_input,
            rating_note_focus,
            saved_rating_note: None,
            composer_input,
            drafts: composer_drafts::ComposerDrafts::default(),
            composer_had_draft_since_modifier_change: false,
            shortcut_modifier_seen_down: false,
            composer_area_focus: cx.focus_handle(),
            approval_hints_visible: false,
            active_prompt_vars: None,
            plain_text_draft: None,
            held_mcp_replies: Vec::new(),
            arena_composer_input: None,
            arena_restored_prompt: None,
            arena_param_form: None,
            quick_ask_input: None,
            palette_input: None,
            palette_model_rows: Default::default(),
            model_picker_input: None,
            global_search_input: None,
            in_chat_find_input: None,
            zed_theme_input: None,
            max_tokens_input: None,
            inspector_system_prompt_input: None,
            folder_instructions_input: None,
            temp_slider,
            top_p_slider,
            provider_key_inputs: HashMap::new(),
            provider_url_inputs: HashMap::new(),
            provider_price_inputs: HashMap::new(),
            knowledge_folder_input: None,
            knowledge_embed_endpoint_input: None,
            knowledge_embed_model_input: None,
            voice_inputs: None,
            web_search_url_input: None,
            web_search_key_input: None,
            import_path_input: None,
            external_config_path_input: None,
            export_path_input: None,
            monthly_budget_input: None,
            sync_folder_input: None,
            sync_passphrase_input: None,
            picked_export: None,
            last_export_click: None,
            last_save_request: 0,
            export_questions: std::collections::VecDeque::new(),
            library_panel: library::LibraryPanel::default(),
            editing_preset_id: None,
            preset_editor_inputs: None,
            preset_editor_hotkey_slot: None,
            preset_editor_provider: None,
            preset_editor_instance: None,
            preset_editor_reasoning_effort: None,
            preset_editor_tools_enabled: true,
            preset_editor_mcp_servers: Vec::new(),
            editing_prompt_id: None,
            prompt_editor_inputs: None,
            prompt_editor_category: PromptCategory::Custom,
            mcp_editor_inputs: None,
            mcp_secret_rows: Vec::new(),
            mcp_form_transport: McpFormTransport::Stdio,
            editing_mcp_server_id: None,
            elicitation_drafts: HashMap::new(),
            shown_elicitation: None,
            elicitations_shown: 0,
            elicitation_focus: cx.focus_handle(),
            ended_elicitation_focus: cx.focus_handle(),
            ended_elicitation_timer: None,
            approval_preview_cache: RefCell::default(),
            tool_output_preview_cache: RefCell::default(),
            tool_image_cache: RefCell::default(),
            arena_diff_cache: RefCell::default(),
            composer_attachment_preview_cache: RefCell::default(),
            generated_image_cache: RefCell::default(),
            composer_turn: composer_turn::ComposerTurn::default(),
            attachment_cache: RefCell::default(),
            other_branch_versions: None,
            attachment_preview_opener: None,
            composer_fit: Rc::default(),
            frame_timing: FrameTimingTracker::new(),
            frame_sampler_scheduled: false,
            frame_sampler_idle_frames: 0,
            frame_sampler_redraw: false,
            #[cfg(test)]
            render_count: 0,
            frame_sampler_generation: 0,
            toast_timer_task: None,
            toast_focus_handles: Vec::new(),
            window_handle: window.window_handle(),
            notification_history_scroll: ScrollHandle::new(),
            on_rss_visibility_change: None,
            live_rss_visible: false,
            latency_probe: None,
            plain_copy_task: None,
            zed_theme_import_task: None,
            sidebar_day_timer: None,
            preference_save_task: None,
            max_tokens_before_edit: None,
            _subscriptions: subscriptions,
        };
        view.sync_live_rss_visibility(window);
        // Pre-warm the two lightweight global popover inputs whose `&self`
        // accessors are read directly before opening in existing call sites;
        // all 49 remaining secondary inputs stay deferred until first open.
        view.ensure_palette_input(window, cx);
        view.ensure_model_picker_input(window, cx);
        view.ensure_visible_inputs(window, cx);
        view.join_workspaces(cx);
        view.sync_frame_sampler(window, cx);
        view.ensure_toast_timer(cx);
        view.schedule_sidebar_day_refresh(cx);
        view.init_composer_drafts(window, cx);
        view.focus_composer(window, cx);
        view
    }

    /// Number of expanded tool-output previews currently cached on this view.
    #[must_use]
    pub fn cached_tool_output_preview_count(&self) -> usize {
        self.tool_output_preview_cache
            .try_borrow()
            .map_or(0, |cache| cache.len())
    }

    /// Number of attachment pictures decoded and ready to paint on this view.
    #[must_use]
    pub fn decoded_attachment_picture_count(&self) -> usize {
        self.attachment_cache
            .try_borrow()
            .map_or(0, |cache| cache.ready_count())
    }

    /// Number of tool-argument approval previews currently cached on this view.
    #[must_use]
    pub fn cached_approval_preview_count(&self) -> usize {
        self.approval_preview_cache
            .try_borrow()
            .map_or(0, |cache| cache.len())
    }

    /// Releases per-conversation view and thread-local render caches when switching
    /// away from or closing a conversation.
    fn clear_conversation_view_caches(&mut self, cx: &mut Context<Self>) {
        for image in self.attachment_cache.get_mut().clear() {
            cx.drop_image(image, None);
        }
        self.other_branch_versions = None;
        if let Ok(mut cache) = self.approval_preview_cache.try_borrow_mut() {
            cache.clear();
        }
        if let Ok(mut cache) = self.tool_output_preview_cache.try_borrow_mut() {
            cache.clear();
        }
        if let Ok(mut cache) = self.artifact_code_layout_cache.try_borrow_mut() {
            *cache = Default::default();
        }
        rich_blocks::clear_rich_block_caches();
        artifact_pane::clear_highlight_cache();
    }

    /// Number of MCP tool images decoded and ready to paint on this view.
    #[must_use]
    pub fn ready_tool_image_count(&self) -> usize {
        self.tool_image_cache
            .try_borrow()
            .map_or(0, |cache| cache.ready_count())
    }

    /// Creates a standalone borderless Quick Ask window view (for `--quick-ask`).
    #[must_use]
    pub fn quick_ask_window(
        mut state: ShaleUiState,
        on_command: CommandCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        state.quick_ask_open = true;
        state.standalone_quick_ask = true;
        state.sync_quick_ask_model();
        let mut view = Self::with_state(state, on_command, window, cx);
        let qa_input = view.ensure_quick_ask_input(window, cx);
        qa_input.update(cx, |input, cx| input.focus(window, cx));
        view
    }

    /// Applies a [`CoreEvent`] that every open window receives.
    ///
    /// Each window shows the toast it may cause, but only one announces it, so a screen reader does
    /// not read it once per window.
    pub fn apply_broadcast_core_event(
        &mut self,
        event: CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.toasts_announced_elsewhere = !self.speaks_for_all_windows(cx);
        self.apply_core_event(event, window, cx);
        self.state.toasts_announced_elsewhere = false;
    }

    /// Whether this is the window that announces shared toasts: the active one, or while another
    /// application is in front, the one that was active last. If that has closed, any single
    /// remaining window will do.
    fn speaks_for_all_windows(&self, cx: &App) -> bool {
        let open_windows = cx.windows();
        let is_open = |id: &gpui_kit::WindowId| open_windows.iter().any(|w| w.window_id() == *id);
        let speaker = cx
            .active_window()
            .map(|active| active.window_id())
            .or_else(|| cx.try_global::<LastActiveWindow>().map(|last| last.0))
            .filter(is_open)
            .or_else(|| open_windows.first().map(|w| w.window_id()));
        speaker == Some(self.window_handle.window_id())
    }

    /// Whether this is a standalone Quick Ask window without any text, answer or error.
    #[must_use]
    pub fn is_unused_quick_ask_window(&self, cx: &App) -> bool {
        let quick_ask = &self.state.quick_ask;
        self.state.standalone_quick_ask
            && !quick_ask.is_streaming
            && quick_ask.response.is_empty()
            && quick_ask.error.is_none()
            && quick_ask.pending_over_budget_confirm.is_none()
            && self
                .quick_ask_input
                .as_ref()
                .is_none_or(|input| input.read(cx).value().trim().is_empty())
    }

    /// Applies an incoming [`CoreEvent`] from the background engine and synchronizes all widgets.
    pub fn apply_core_event(
        &mut self,
        event: CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            event,
            CoreEvent::ModelsUpdated { .. }
                | CoreEvent::ProvidersUpdated { .. }
                | CoreEvent::LocalRuntimesDiscovered { .. }
        ) {
            self.palette_model_rows.take();
        }
        if let Some(saving) = self.standalone_save {
            match &event {
                // Emitted after the write, so closing the only window (which quits the app)
                // can no longer cut the save off.
                CoreEvent::ConversationLoaded { tree } if tree.conversation().id == saving => {
                    window.remove_window();
                    return;
                }
                // This window draws no toasts. Show the failure next to the answer instead.
                // Other errors say nothing about this save, which may still succeed.
                CoreEvent::QuickAskPromotionFailed {
                    conversation_id,
                    error,
                } if *conversation_id == saving => {
                    self.standalone_save = None;
                    self.standalone_save_failed = self.state.quick_ask.answered_prompt.is_some();
                    self.state.quick_ask.error = Some(format!("Could not save this chat: {error}"));
                    cx.notify();
                }
                _ => {}
            }
        }
        self.settle_quick_ask_promotion(&event);
        if matches!(event, CoreEvent::ArenaStarted { window_id, .. } if window_id == self.state.window_id)
        {
            self.bump_arena_entrance_generation();
        }
        if let CoreEvent::FolderSaveFinished {
            window_id,
            request_id,
            outcome,
        } = event
        {
            if window_id == self.state.window_id {
                self.finish_folder_save(request_id, outcome, window, cx);
            }
            return;
        }
        if self.redirect_late_attachment(&event) {
            return;
        }
        if let CoreEvent::SaveDestinationChecked {
            window_id,
            request_id,
            permission,
        } = event
        {
            if window_id == self.state.window_id
                && let Some(picked) = &mut self.picked_export
                && picked.request_id == request_id
            {
                picked.permission = permission;
            }
            return;
        }
        if let CoreEvent::ExportNeedsReplaceConfirmation {
            window_id,
            conversation_id,
            format,
            destination,
            existing,
        } = event
        {
            if window_id == self.state.window_id {
                self.export_questions.push_back(ExportQuestion {
                    conversation_id,
                    format,
                    destination,
                    existing,
                });
                // Otherwise the answer to the question on screen brings up this one.
                if self.export_questions.len() == 1 {
                    self.ask_before_replacing_export(window, cx);
                }
            }
            return;
        }
        if let CoreEvent::LibraryTransferUpdated { window_id, update } = event {
            if window_id == self.state.window_id {
                self.apply_library_update(*update, cx);
            }
            return;
        }
        let previous_chat = self.state.active_conversation_id();
        let was_confirming_delete = self.state.pending_delete.is_some();
        let Some(event) = self.apply_mcp_context_event(event, window, cx) else {
            return;
        };
        // The slash menu keeps its selection by row, and new lists move the rows.
        let selected_slash_item = (self.state.slash_menu_open
            && matches!(
                event,
                CoreEvent::McpCatalogUpdated { .. } | CoreEvent::McpServersUpdated { .. }
            ))
        .then(|| {
            let draft = self.composer_input.read(cx).value();
            let items = self.state.filtered_slash_menu_items(&draft);
            (draft, items.get(self.state.slash_menu_selected).cloned())
        });
        self.refresh_untouched_rename_box(&event, window, cx);
        // Loaded sessions reach every window, but only the one that asked for it reopens it.
        let requested_arena_prompt = match &event {
            CoreEvent::ArenaSessionLoaded {
                window_id, session, ..
            } if *window_id == self.state.window_id
                && self.state.arena_history.pending_reopen == Some(session.id) =>
            {
                Some(session.prompt.clone())
            }
            _ => None,
        };
        let was_hydrated = self.state.preferences_hydrated;
        let draft_context = self.before_core_event(&event, window, cx);
        let is_load = matches!(
            event,
            CoreEvent::ConversationLoaded { .. } | CoreEvent::ConversationCreated { .. }
        );
        if is_load {
            // Save an unsent system prompt edit before another chat replaces it.
            self.bind_edited_conversation();
        }
        let shown_models = self
            .state
            .model_picker_target
            .is_some()
            .then(|| self.model_picker_matches(cx));
        let had_rating_note = self.state.rating_note_editor.is_some();
        let previous_language = self.state.language;
        let stored_language = match &event {
            CoreEvent::PreferencesLoaded { preferences } => Some(preferences.language),
            _ => None,
        };
        let mut effect = self.state.apply_engine_event(event);
        if let Some(stored) = stored_language {
            // The stored language is an old one if the chosen one could not be saved.
            self.state.language = crate::i18n::language_after_load(stored, cx);
        }
        if self.state.language != previous_language {
            self.apply_language(window, cx);
        }
        if had_rating_note {
            if self.state.rating_note_editor.is_none() {
                self.release_rating_note_focus(window, cx);
            }
            self.close_hidden_rating_note(window, cx);
        }
        if was_confirming_delete && self.state.pending_delete.is_none() {
            // The item is gone, and with it the focused dialog and the button that opened it.
            // Without a rendered focus target the workspace shortcuts would stop working.
            self.delete_confirm_previous_focus = None;
            self.focus_handle.focus(window, cx);
        }
        if effect.conversation_changed {
            self.clear_conversation_view_caches(cx);
        }
        if let Some((draft, selected)) = selected_slash_item {
            self.state.slash_menu_selected = self
                .state
                .filtered_slash_menu_items(&draft)
                .iter()
                .position(|item| Some(item) == selected.as_ref())
                .unwrap_or(0);
        }
        if is_load {
            // A chat that this window created starts with what the window shows.
            self.bind_edited_conversation();
        }
        if let Some(shown) = shown_models {
            self.keep_model_picker_selection(&shown, cx);
        }
        // The state keeps the request pending when it refuses the session.
        if let Some(prompt) = requested_arena_prompt
            && self.state.arena_history.pending_reopen.is_none()
        {
            self.reset_arena_scroll();
            self.restore_arena_prompt(prompt, window, cx);
        }
        // Covers every way to end up in another chat, including deletion. A window
        // without a chat that gets its first one keeps its draft and dictation.
        if previous_chat.is_some() && self.state.active_conversation_id() != previous_chat {
            self.cancel_dictation();
        }
        if let Some(text) = effect.restore_composer_text.take() {
            self.replace_composer_text(text, window, cx);
        }
        if let Some((conversation_id, message_id)) = effect.reveal_message {
            self.emit_command(AppCommand::RevealMessage {
                conversation_id,
                message_id,
            });
        }
        if let Some(ref edit_id) = self.editing_mcp_server_id
            && !self.state.mcp_servers.iter().any(|(c, _)| c.id == *edit_id)
        {
            self.cancel_edit_mcp_server(window, cx);
        }
        self.sync_elicitation_drafts(window, cx);
        if let Some(count) = effect.reset_scroller {
            self.scroller.update(cx, |s, cx| {
                s.reset(count, cx);
                if let Some(row_ix) = effect.scroll_to_row {
                    s.scroll_to_item(row_ix, cx);
                } else if effect.scroll_to_end && count > 0 {
                    s.scroll_to_end(cx);
                }
            });
        } else {
            let remeasure_rows = effect.remeasure_rows();
            if !remeasure_rows.is_empty() {
                self.scroller.update(cx, |s, cx| {
                    for row_ix in remeasure_rows {
                        s.remeasure_items(row_ix..row_ix + 1, cx);
                    }
                });
            }
        }
        if let Some(theme) = effect.imported_theme {
            apply_shale_theme_with_typography(
                &theme,
                self.state.ui_font_scale,
                self.state.prose_size_px,
                self.state.code_size_px,
                cx,
            );
        }
        if effect.apply_preferences_theme && !was_hydrated && self.state.artifact_pane.open {
            // A pane left open by the last session needs the same room as one opened now.
            self.auto_collapse_inspector_for_artifact_pane(window);
        }
        if effect.apply_preferences_theme {
            let theme = match self.state.active_theme() {
                // An imported theme can reach a secondary window after the preferences naming
                // it. Keep the app-wide theme then; `ThemesImported` applies the real one.
                None if self.state.inherit_global_theme => None,
                None => Some(self.state.effective_theme()),
                found => found,
            };
            if let Some(theme) = theme {
                if !is_shale_theme_applied(
                    &theme.name,
                    theme.appearance == ThemeAppearance::Dark,
                    self.state.ui_font_scale,
                    self.state.prose_size_px,
                    self.state.code_size_px,
                    cx,
                ) {
                    apply_shale_theme_with_typography(
                        &theme,
                        self.state.ui_font_scale,
                        self.state.prose_size_px,
                        self.state.code_size_px,
                        cx,
                    );
                }
            } else {
                apply_typography_settings(
                    self.state.prose_size_px,
                    self.state.code_size_px,
                    self.state.ui_font_scale,
                    cx,
                );
            }
            crate::theme::set_always_visible_focus_rings_global(
                self.state.always_visible_focus_rings,
                cx,
            );
        }
        if let Some(mode) = effect.sync_send_mode {
            let submit_on_enter = mode == SendMode::EnterSends;
            self.composer_input
                .update(cx, |s, cx| s.set_submit_on_enter(submit_on_enter, cx));
            if let Some(arena_input) = &self.arena_composer_input {
                arena_input.update(cx, |s, cx| s.set_submit_on_enter(submit_on_enter, cx));
            }
        }
        if let Some(budget) = effect.sync_monthly_budget
            && let Some(monthly_budget_input) = &self.monthly_budget_input
        {
            let formatted = format!("{budget:.2}");
            if monthly_budget_input.read(cx).value().as_ref() != formatted.as_str() {
                monthly_budget_input.update(cx, |s, cx| s.set_value(formatted, window, cx));
            }
        }
        if effect.sync_knowledge_embeddings {
            if let Some(endpoint_input) = &self.knowledge_embed_endpoint_input {
                let endpoint = self.state.knowledge_embeddings.endpoint_url.clone();
                if endpoint_input.read(cx).value().as_ref() != endpoint.as_str() {
                    endpoint_input.update(cx, |s, cx| s.set_value(endpoint, window, cx));
                }
            }
            if let Some(model_input) = &self.knowledge_embed_model_input {
                let model = self.state.knowledge_embeddings.model.clone();
                if model_input.read(cx).value().as_ref() != model.as_str() {
                    model_input.update(cx, |s, cx| s.set_value(model, window, cx));
                }
            }
        }
        if effect.persist_preferences {
            self.persist_preferences();
        }
        if let Some(preset) = effect.unsaved_preset
            && self.is_preset_editor_empty(cx)
        {
            self.fill_preset_editor(&preset, window, cx);
        }
        if effect.sync_web_search {
            let url = self.state.web_search.searxng_url.clone();
            // An input that does not exist yet starts with the saved URL.
            if let Some(input) = &self.web_search_url_input
                && input.read(cx).value().as_ref() != url.as_str()
            {
                input.update(cx, |s, cx| s.set_value(url, window, cx));
            }
        }
        if effect.sync_voice
            && let Some(inputs) = &self.voice_inputs
        {
            inputs.sync(&self.state.voice, window, cx);
        }
        if let Some(transcript) = effect.insert_dictation {
            self.insert_dictation(&transcript, window, cx);
        }
        if effect.sync_provider_urls {
            self.sync_provider_url_widgets(window, cx);
        }
        if effect.sync_provider_prices {
            self.sync_provider_price_inputs(window, cx);
        }
        if effect.sync_secret_store_placeholders {
            self.sync_secret_store_placeholders(window, cx);
        }
        if effect.sync_model_params {
            self.sync_model_param_widgets(window, cx);
        }
        if let Some(conversation_id) = effect.reload_conversation {
            self.emit_command(AppCommand::SelectConversation { conversation_id });
        }
        if let Some((conversation_id, overrides)) = effect.persist_knowledge_overrides {
            for (folder_id, enabled) in overrides {
                self.emit_command(AppCommand::SetConversationKnowledgeFolder {
                    conversation_id,
                    folder_id,
                    enabled: Some(enabled),
                });
            }
        }
        self.after_core_event(&draft_context, window, cx);
        if let Some(prompt) = effect.returned_arena_prompt {
            self.restore_returned_arena_prompt(prompt, window, cx);
        }
        if effect.repeat_global_search {
            let cmd = self.state.repeat_global_search(50);
            self.emit_command(cmd);
        }
        if let Some(request_id) = effect.restore_failed_send
            && self.composer_is_empty(cx)
        {
            self.move_failed_send_to_composer(request_id, window, cx);
        }
        if effect.open_quick_ask {
            cx.activate(true);
            window.activate_window();
            if self.state.standalone_quick_ask {
                let qa_input = self.ensure_quick_ask_input(window, cx);
                qa_input.update(cx, |input, cx| input.focus(window, cx));
            } else {
                self.open_quick_ask(window, cx);
            }
        }
        if let Some(activity) = effect.activity {
            self.report_activity(activity, window, cx);
        }
        self.open_requested_activity(window, cx);
        self.withdraw_settled_notifications(cx);
        self.sync_live_rss_visibility(window);
        self.sync_frame_sampler(window, cx);
        self.ensure_toast_timer(cx);
        if let Some(probe) = &self.latency_probe {
            probe.maybe_start_if_dataset_ready(
                &cx.entity().downgrade(),
                self.state.active_message_count(),
                window,
            );
        }
        cx.notify();
    }

    /// Shows a new title in an open rename box that still holds the old one unchanged. Deleting
    /// the message behind an automatic title replaces the title, and confirming the box would
    /// otherwise bring the old one back.
    fn refresh_untouched_rename_box(
        &mut self,
        event: &CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let CoreEvent::ConversationUpdated { conversation } = event else {
            return;
        };
        if self.state.renaming_conversation_id != Some(conversation.id) {
            return;
        }
        let Some(rename_input) = &self.rename_input else {
            return;
        };
        let untouched = self.state.conversations.iter().any(|summary| {
            summary.id == conversation.id
                && summary.title != conversation.title
                && rename_input.read(cx).value().as_ref() == summary.title
        });
        if untouched {
            let title = conversation.title.clone();
            rename_input.update(cx, |input, cx| input.set_value(title, window, cx));
        }
    }

    /// Drops state that events this window has missed may have made wrong. Call it before
    /// asking the engine for the current state with [`AppCommand::SyncWindowState`].
    pub fn forget_after_missed_events(&mut self, cx: &mut Context<Self>) {
        if self.state.forget_after_missed_events() {
            let cmd = self.state.repeat_global_search(50);
            self.emit_command(cmd);
        }
        cx.notify();
    }

    /// Minimum MiB delta required before an incoming RSS sample triggers a UI repaint.
    pub const RSS_UPDATE_THRESHOLD_MIB: f32 = 0.1;

    /// Registers a callback invoked whenever this window's live-RSS indicator transitions
    /// between actively visible (`true`) and hidden/inactive (`false`).
    #[must_use]
    pub fn with_rss_visibility_callback(mut self, callback: RssVisibilityCallback) -> Self {
        if self.live_rss_visible {
            callback(true);
        }
        self.on_rss_visibility_change = Some(callback);
        self
    }

    /// Returns whether this window is currently focused, visible, wide enough to display
    /// the titlebar performance chip, and has the performance chip enabled.
    #[must_use]
    pub fn is_live_rss_visible(&self, window: &Window) -> bool {
        !self.state.standalone_quick_ask
            && self.state.show_perf_chip
            && window.is_window_active()
            && window.is_visible()
            && f32::from(window.viewport_size().width) / self.state.ui_font_scale.max(1.0)
                >= titlebar::ULTRA_COMPACT_TITLEBAR_WIDTH
    }

    /// Synchronizes cached live-RSS visibility state and notifies the host callback only on transitions.
    pub(crate) fn sync_live_rss_visibility(&mut self, window: &Window) {
        let visible = self.is_live_rss_visible(window);
        if visible != self.live_rss_visible {
            self.live_rss_visible = visible;
            if let Some(cb) = &self.on_rss_visibility_change {
                cb(visible);
            }
        }
    }

    /// Applies an updated process RSS measurement (in MiB) only when this window is actively
    /// displaying the live performance chip and the delta meets [`Self::RSS_UPDATE_THRESHOLD_MIB`].
    ///
    /// Returns `true` if `cx.notify()` was invoked. When inactive, minimized/hidden, or when
    /// the perf chip is disabled/collapsed, this performs zero state writes and zero repaints.
    pub fn apply_rss_mb_if_visible(
        &mut self,
        rss_mb: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_live_rss_visibility(window);
        if !rss_mb.is_finite() || rss_mb <= 0.0 || !self.live_rss_visible {
            return false;
        }
        if (self.state.perf.rss_mb - rss_mb).abs() < Self::RSS_UPDATE_THRESHOLD_MIB {
            return false;
        }
        self.state.perf.rss_mb = rss_mb;
        self.frame_sampler_redraw = true;
        cx.notify();
        true
    }

    /// Attaches an opt-in native-window keystroke-to-present and 10k-message scroll
    /// presentation probe (`#362`). Normal non-benchmark launches never call this and
    /// incur zero runtime overhead.
    pub fn attach_native_latency_probe(
        &mut self,
        config: NativeLatencyBenchConfig,
        on_complete: NativeLatencyCompleteCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let probe = NativeLatencyProbe::new(config, on_complete);
        probe.maybe_start_if_dataset_ready(
            &cx.entity().downgrade(),
            self.state.active_message_count(),
            window,
        );
        self.latency_probe = Some(probe);
        cx.notify();
    }

    /// Returns `true` when an attached native latency probe has completed all phases.
    #[must_use]
    pub fn is_native_latency_probe_completed(&self) -> bool {
        self.latency_probe
            .as_ref()
            .is_some_and(NativeLatencyProbe::is_completed)
    }

    /// Returns `true` if an opt-in native latency probe is currently attached.
    #[must_use]
    pub fn has_native_latency_probe(&self) -> bool {
        self.latency_probe.is_some()
    }

    /// Updates whether the titlebar performance chip is shown, persists preferences,
    /// and starts or stops live GPUI frame-interval sampling accordingly.
    pub fn set_show_perf_chip(&mut self, show: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.state.show_perf_chip = show;
        self.sync_live_rss_visibility(window);
        self.sync_frame_sampler(window, cx);
        self.persist_preferences();
        cx.notify();
    }

    /// Starts or stops the `window.on_next_frame` frame-interval sampler based on
    /// whether the user can currently watch the performance chip in this window
    /// ([`Self::is_live_rss_visible`]). Otherwise no frame callbacks are scheduled and
    /// stale samples are cleared, so the gap is not measured as one slow frame.
    ///
    /// A pending `on_next_frame` callback makes the window produce a frame, so the sampler
    /// stops after [`FRAME_SAMPLER_SETTLE_FRAMES`] frames without a redraw. The next render
    /// starts it again (see [`Self::note_render_for_frame_sampler`]).
    pub(crate) fn sync_frame_sampler(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_live_rss_visible(window) {
            // One last repaint, so that an unfocused window does not keep showing an old rate.
            if self.state.perf.fps.is_some() {
                cx.notify();
            }
            self.frame_sampler_generation = self.frame_sampler_generation.wrapping_add(1);
            self.frame_sampler_scheduled = false;
            self.frame_sampler_redraw = false;
            self.frame_timing.reset();
            self.state.perf.fps = None;
            self.state.perf.frame_time_ms = None;
            self.state.perf.p95_frame_ms = None;
            return;
        }
        if self.frame_sampler_scheduled {
            return;
        }
        self.frame_sampler_scheduled = true;
        self.frame_sampler_idle_frames = 0;
        self.frame_sampler_generation = self.frame_sampler_generation.wrapping_add(1);
        let generation = self.frame_sampler_generation;
        self.schedule_next_frame_sample(generation, window, cx);
    }

    /// Keeps the frame sampler running, or resumes it, because the view is being drawn.
    ///
    /// Renders that only update the chip do not count. Otherwise a readout that keeps changing
    /// would keep the sampler, and with it the window, awake forever.
    fn note_render_for_frame_sampler(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.frame_sampler_redraw) || !self.is_live_rss_visible(window) {
            return;
        }
        self.frame_sampler_idle_frames = 0;
        self.sync_frame_sampler(window, cx);
    }

    fn schedule_next_frame_sample(
        &self,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        window.on_next_frame(move |window, app| {
            let _ = weak.update(app, |this, cx| {
                this.on_frame_tick(generation, std::time::Instant::now(), window, cx);
            });
        });
    }

    /// Processes a single frame timestamp from the active `on_next_frame` loop.
    fn on_frame_tick(
        &mut self,
        generation: u64,
        now: std::time::Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.show_perf_chip || generation != self.frame_sampler_generation {
            return;
        }
        self.record_frame_timestamp(now, cx);
        self.frame_sampler_idle_frames = self.frame_sampler_idle_frames.saturating_add(1);
        if self.frame_sampler_idle_frames >= FRAME_SAMPLER_SETTLE_FRAMES {
            self.frame_sampler_scheduled = false;
            self.frame_timing.pause();
            return;
        }
        self.schedule_next_frame_sample(generation, window, cx);
    }

    /// Feeds a measured frame timestamp into the rolling frame-timing tracker and
    /// publishes updated FPS / frame-time metrics to [`PerfMetrics`] when due.
    pub fn record_frame_timestamp(&mut self, now: std::time::Instant, cx: &mut Context<Self>) {
        if !self.state.show_perf_chip {
            return;
        }
        if self.frame_timing.record_frame_at(now)
            && self
                .frame_timing
                .should_publish(now, std::time::Duration::from_millis(250))
        {
            let (fps, avg_ms, p95_ms) = self.frame_timing.snapshot();
            let changed = self.state.perf.fps.map(f32::round) != fps.map(f32::round)
                || self.state.perf.fps.is_none() != fps.is_none();
            self.state.perf.fps = fps;
            self.state.perf.frame_time_ms = avg_ms;
            self.state.perf.p95_frame_ms = p95_ms;
            if changed {
                self.frame_sampler_redraw = true;
                cx.notify();
            }
        }
    }

    /// Ensures the single lightweight GPUI toast-expiry timer is running whenever any active
    /// toast has a finite auto-dismiss countdown, and tears it down once none remain.
    ///
    /// Countdowns are suspended while the window is inactive or a toast has keyboard focus, so a
    /// message cannot expire while the user is away from it or reaching for it.
    pub(crate) fn ensure_toast_timer(&mut self, cx: &mut Context<Self>) {
        if self.state.window_inactive || !self.state.has_expiring_notifications() {
            self.toast_timer_task = None;
            return;
        }
        if self.toast_timer_task.is_some() {
            return;
        }
        const TICK_MS: u64 = 250;
        let window_handle = self.window_handle;
        self.toast_timer_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(TICK_MS))
                    .await;
                let keep_running = window_handle
                    .update(cx, |_, window, cx| {
                        this.update(cx, |view, cx| {
                            if view.toast_has_focus(window) {
                                return true;
                            }
                            let dismissed = view.state.advance_notification_timers(TICK_MS);
                            let still_expiring = view.state.has_expiring_notifications();
                            if !still_expiring {
                                view.toast_timer_task = None;
                            }
                            if dismissed {
                                cx.notify();
                            }
                            still_expiring
                        })
                        .unwrap_or_default()
                    })
                    .unwrap_or_default();
                if !keep_running {
                    break;
                }
            }
        }));
    }

    /// Records the active preset, model, and parameters on the open conversation.
    pub(crate) fn bind_active_conversation(&mut self) {
        if let Some(command) = self.state.bind_active_conversation() {
            self.emit_command(command);
        }
    }

    /// Records the selection on the open conversation only if the user changed it.
    fn bind_edited_conversation(&mut self) {
        if let Some(command) = self.state.bind_edited_conversation() {
            self.emit_command(command);
        }
    }

    /// Records a sampling parameter change on the open conversation and the defaults.
    pub(crate) fn commit_sampling_choice(&mut self) {
        self.state.commit_sampling_choice();
        self.bind_active_conversation();
    }

    fn rebind_after_one_off_turn(&mut self) {
        if let Some(command) = self.state.rebind_after_one_off_turn() {
            self.emit_command(command);
        }
    }

    /// Returns the card for a new turn with `model` and saves an unsaved system prompt edit on
    /// the chat.
    ///
    /// If the card is unclear or gone, asks the user to choose. The caller must then send
    /// nothing. The turn never goes to another card.
    pub(crate) fn begin_turn(
        &mut self,
        model: &ModelSelection,
        cx: &mut Context<Self>,
    ) -> Result<Option<ProviderId>, ProviderChoiceError> {
        let provider_id = self.request_provider_for(model, cx)?;
        // The engine records the turn's model and parameters with the message itself.
        if let Some(command) = self.state.bind_conversation_for_turn() {
            self.emit_command(command);
        }
        Ok(provider_id)
    }

    /// Redraws the sidebar for the current local day and waits for the next one.
    ///
    /// The redraw also renews the age labels, and regroups the list only if the day or the time
    /// zone changed.
    fn refresh_sidebar_day(&mut self, cx: &mut Context<Self>) {
        self.schedule_sidebar_day_refresh(cx);
        cx.notify();
    }

    /// Starts the single timer that fires when the next local day begins, replacing any earlier
    /// one. Nothing wakes the app in between.
    fn schedule_sidebar_day_refresh(&mut self, cx: &mut Context<Self>) {
        // Aim just past midnight, so that a timer that runs slightly fast does not fire on the
        // old day.
        const PAST_MIDNIGHT: Duration = Duration::from_secs(1);
        let now = chrono::Utc::now();
        let delay = (self.state.next_sidebar_day_start(now) - now)
            .to_std()
            .unwrap_or_default()
            + PAST_MIDNIGHT;
        self.sidebar_day_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |view, cx| view.refresh_sidebar_day(cx));
        }));
    }

    /// Saves the current sanitized workspace preferences, or only the change when this window
    /// does not know the stored ones yet.
    pub(crate) fn persist_preferences(&mut self) {
        let command = self.state.save_preferences_command();
        self.emit_command(command);
    }

    /// Saves the monthly budget settings after the user changed one of them.
    pub(crate) fn persist_budget(&mut self) {
        if self.state.awaits_stored_preferences() {
            // The budget command would send defaults for the settings that did not change.
            self.persist_preferences();
            return;
        }
        self.emit_command(AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd: self.state.monthly_budget_usd,
            warning_pct: Some(self.state.budget_warning_pct),
            confirm_over_budget: Some(self.state.confirm_over_budget_send),
        });
    }

    /// Changes one preference and saves it at once, without touching what other windows saved.
    pub(crate) fn change_preference(
        &mut self,
        change: shale_core::PreferenceChange,
        cx: &mut Context<Self>,
    ) {
        self.state.change_preference(change);
        self.send_preference_changes();
        cx.notify();
    }

    /// Changes one preference and saves it once the user stops typing.
    fn change_preference_after_pause(
        &mut self,
        change: shale_core::PreferenceChange,
        cx: &mut Context<Self>,
    ) {
        self.state.change_preference(change);
        self.preference_save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PREFERENCE_SAVE_DELAY).await;
            // An error means the view is gone, and it sent its changes when it was dropped.
            let _ = this.update(cx, |view, _| view.send_preference_changes());
        }));
    }

    /// Emits [`AppCommand::ChangePreference`] for every change that still waits to be saved.
    fn send_preference_changes(&mut self) {
        for change in self.state.take_unsent_preference_changes() {
            self.emit_command(AppCommand::ChangePreference { change });
        }
        // A prompt written in an open chat is saved with that chat.
        self.bind_edited_conversation();
    }

    /// Copies the inspector's system prompt editor into the state and saves a real edit.
    fn sync_system_prompt_from_editor(&mut self, cx: &mut Context<Self>) {
        let Some(input) = &self.inspector_system_prompt_input else {
            return;
        };
        let text = input.read(cx).value();
        let prompt = (!text.trim().is_empty()).then(|| text.to_string());
        if self.state.model_params.system_prompt == prompt {
            return;
        }
        // With no prompt of its own, the editor shows the active preset's. Opening it must
        // not store that text as if the user had typed it.
        let shows_inherited_prompt = self.state.active_tree.is_none()
            && self.state.model_params.system_prompt.is_none()
            && self
                .state
                .active_preset()
                .is_some_and(|preset| preset.system_prompt == text.as_ref());
        if shows_inherited_prompt {
            self.state.model_params.system_prompt = prompt;
        } else {
            self.change_preference_after_pause(
                shale_core::PreferenceChange::SystemPrompt(prompt),
                cx,
            );
        }
    }

    /// Text of the inspector's Max tokens field for the stored value.
    fn max_tokens_text(&self) -> String {
        self.state
            .model_params
            .max_tokens
            .map(|limit| limit.to_string())
            .unwrap_or_default()
    }

    fn warn_invalid_max_tokens(&mut self, cx: &mut Context<Self>) {
        self.state.push_notification(
            NotificationLevel::Warning,
            "Invalid max tokens",
            "Max tokens must be a positive integer (or leave blank).",
        );
        cx.notify();
    }

    /// Validates a new global Quick Ask shortcut and requests it with
    /// [`AppCommand::RebindGlobalShortcut`], or surfaces a conflict banner.
    ///
    /// The saved shortcut stays as it is until the engine reports the new one in
    /// [`CoreEvent::PreferencesLoaded`]. The system may still reject it, and any
    /// preference save meanwhile must not store a shortcut that does not work.
    pub(crate) fn apply_global_shortcut_rebind(&mut self, raw: &str, cx: &mut Context<Self>) {
        self.state.recording_global_shortcut = false;
        match crate::state::validate_global_shortcut_input(raw) {
            Ok(canonical) => {
                self.state.global_shortcut_conflict = None;
                self.emit_command(AppCommand::RebindGlobalShortcut {
                    shortcut: canonical,
                });
            }
            Err(conflict) => {
                self.state.global_shortcut_conflict = Some(conflict);
            }
        }
        cx.notify();
    }

    /// Chooses whether the next launch opens the last chat, and persists preferences.
    pub(crate) fn set_restore_last_conversation(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.state.restore_last_conversation = enabled;
        self.persist_preferences();
        cx.notify();
    }

    /// Requests a fresh probe of the native global hotkey backend / Wayland portal.
    pub(crate) fn refresh_global_hotkey_status(&mut self, cx: &mut Context<Self>) {
        self.emit_command(AppCommand::RefreshGlobalHotkeyStatus);
        cx.notify();
    }

    /// Returns whether reduced motion is active via user preference or OS accessibility settings.
    #[must_use]
    pub(crate) fn is_reduced_motion(&self, cx: &gpui_kit::App) -> bool {
        self.state.reduced_motion || cx.reduce_motion()
    }

    /// Advances the Arena column entrance generation so columns replay their 40 ms stagger.
    pub(crate) fn bump_arena_entrance_generation(&mut self) {
        self.arena_entrance_generation = self.arena_entrance_generation.wrapping_add(1).max(1);
    }

    /// Returns whether the Inspector is effectively collapsed for the current window width.
    #[must_use]
    pub(crate) fn effective_inspector_collapsed(&self, window: &Window) -> bool {
        let vw: f32 = window.viewport_size().width.into();
        self.state.effective_inspector_collapsed_for_width(vw)
    }

    /// Estimates the center Chat pane width from the active viewport and open panels.
    #[must_use]
    pub(crate) fn estimated_center_width(&self, window: &Window) -> f32 {
        let vw: f32 = window.viewport_size().width.into();
        let sidebar_w = if self.state.sidebar_collapsed {
            48.0
        } else {
            240.0
        };
        let inspector_w =
            if self.state.mode == AppMode::Chat && !self.effective_inspector_collapsed(window) {
                320.0
            } else {
                0.0
            };
        (vw - sidebar_w - inspector_w).max(320.0)
    }

    /// Toggles the Inspector panel cleanly across both wide and narrow viewports.
    pub fn toggle_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let vw: f32 = window.viewport_size().width.into();
        self.state.toggle_inspector_for_width(vw);
        if !self.effective_inspector_collapsed(window) {
            self.ensure_max_tokens_input(window, cx);
            if self.state.inspector_system_prompt_open {
                self.ensure_inspector_system_prompt_input(window, cx);
            }
        }
        self.persist_preferences();
        cx.notify();
    }

    /// Switches the active workspace mode (`Chat`, `Arena`, `Settings`).
    pub fn set_mode(&mut self, mode: AppMode, window: &mut Window, cx: &mut Context<Self>) {
        let was_arena = self.state.mode == AppMode::Arena;
        // Settings always opens at the top; a provider deep link scrolls on from there.
        if mode == AppMode::Settings && self.state.mode != AppMode::Settings {
            self.settings_scroll_handle.set_offset(Default::default());
        }
        self.pending_provider_reveal = None;
        self.close_quick_ask_state(cx);
        self.state.mode = mode;
        self.state.recording_global_shortcut = false;
        if self.state.pending_delete.is_some() {
            self.cancel_pending_delete(window, cx);
        }
        self.close_command_palette(window, cx);
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.notification_history_open = false;
        self.dialog_overlay_origin = None;
        if mode != AppMode::Chat && self.state.in_chat_find_open {
            self.close_in_chat_find_state(cx);
        }
        if mode == AppMode::Arena {
            self.state.sync_default_arena_slots();
            self.ensure_arena_composer_input(window, cx);
            if !was_arena {
                self.bump_arena_entrance_generation();
            }
        } else if mode == AppMode::Settings {
            self.ensure_settings_tab_inputs(self.state.settings_tab, window, cx);
        }
        cx.notify();
    }

    /// Opens the in-window Quick Ask floating overlay over the current workspace mode,
    /// capturing the previously focused element so dismissing restores focus.
    pub fn open_quick_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.pending_delete.is_some() {
            // Return focus to the control that opened the dialog before it is captured below.
            // The dialog's own buttons are not rendered once Quick Ask replaces it.
            self.cancel_pending_delete(window, cx);
        }
        // The folder dialog stays open below Quick Ask, and keeps the control it returns to.
        let is_above_folder_editor = self.is_folder_editor_on_top();
        if is_above_folder_editor {
            self.quick_ask_previous_focus = window.focused(cx);
        } else if !self.state.quick_ask_open {
            let qa_fh = self
                .quick_ask_input
                .as_ref()
                .map(|i| i.read(cx).focus_handle(cx));
            // Opened from a dialog overlay, Quick Ask takes over the control that overlay would
            // have returned to, because the overlay itself is closed below.
            self.capture_dialog_overlay_origin(window, cx);
            self.quick_ask_previous_focus = self
                .dialog_overlay_origin
                .take()
                .map(|(_, handle)| handle)
                .filter(|handle| qa_fh.as_ref() != Some(handle));
        }
        if self.state.folder_ui.editor.is_none() {
            self.dialog_overlay_origin = None;
        }
        self.close_command_palette(window, cx);
        self.close_model_picker(window, cx);
        self.state.recording_global_shortcut = false;
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.notification_history_open = false;
        self.state.quick_ask_open = true;
        self.state.quick_ask.model_picker_open = false;
        self.state.sync_quick_ask_model();
        let qa_input = self.ensure_quick_ask_input(window, cx);
        qa_input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Toggles the in-window Quick Ask floating overlay without altering the underlying mode.
    pub fn toggle_quick_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.quick_ask_open {
            self.dismiss_quick_ask(window, cx);
        } else {
            self.open_quick_ask(window, cx);
        }
    }

    /// Clears Quick Ask overlay state when navigating away to another view or overlay.
    pub(crate) fn close_quick_ask_state(&mut self, cx: &mut Context<Self>) {
        if self.state.quick_ask_open {
            self.cancel_quick_ask(cx);
            self.state.quick_ask.model_picker_open = false;
            self.state.quick_ask.pending_over_budget_confirm = None;
            self.state.quick_ask_open = false;
            // A dialog overlay opened over Quick Ask would return to a control inside the card that
            // is closing here. Hand it the control Quick Ask itself would have returned to.
            if self.dialog_overlay_origin.is_some() {
                self.dialog_overlay_origin = self
                    .quick_ask_previous_focus
                    .take()
                    .map(|handle| (self.state.mode, handle));
            }
        }
        self.quick_ask_previous_focus = None;
    }

    /// Toggles between Shale Dark and Shale Light themes atomically.
    pub fn set_theme_dark(&mut self, dark: bool, cx: &mut Context<Self>) {
        let tokens = if dark {
            crate::theme::shale_dark_tokens()
        } else {
            crate::theme::shale_light_tokens()
        };
        self.apply_named_theme(tokens, cx);
    }

    /// Live-applies any built-in or community/imported [`ShaleThemeTokens`] with active typography.
    /// This is a direct choice of one theme, so Shale stops following the system.
    pub fn apply_named_theme(&mut self, tokens: ShaleThemeTokens, cx: &mut Context<Self>) {
        self.state.theme_follows_system = false;
        self.state.is_dark = tokens.appearance == ThemeAppearance::Dark;
        self.state.active_theme_name = tokens.name.clone();
        apply_shale_theme_with_typography(
            &tokens,
            self.state.ui_font_scale,
            self.state.prose_size_px,
            self.state.code_size_px,
            cx,
        );
        self.persist_preferences();
        cx.notify();
    }

    /// Attaches a multi-window host callback invoked on `Cmd/Ctrl+Shift+N` or "Open in New Window".
    #[must_use]
    pub fn with_new_window_callback(mut self, callback: NewWindowCallback) -> Self {
        self.on_new_window = Some(callback);
        self
    }

    /// Replaces the multi-window host callback after construction.
    pub fn set_new_window_callback(&mut self, callback: NewWindowCallback) {
        self.on_new_window = Some(callback);
    }

    /// Requests opening a new independent workspace window (optionally focused on `conversation_id`).
    pub fn open_new_window(
        &mut self,
        conversation_id: Option<ConversationId>,
        cx: &mut Context<Self>,
    ) {
        if let Some(cb) = &self.on_new_window {
            cb(conversation_id);
        } else {
            self.state.push_notification(
                NotificationLevel::Info,
                "Multi-window unavailable",
                "No window manager callback attached to this view.",
            );
            cx.notify();
        }
    }

    /// Returns `true` when high-visibility 2px focus rings should be rendered.
    #[must_use]
    pub fn focus_ring_high_visibility(&self) -> bool {
        self.state.always_visible_focus_rings
            || is_high_contrast_theme_name(&self.state.active_theme_name)
    }

    /// Cycles through the built-in themes live.
    pub fn cycle_builtin_theme(&mut self, cx: &mut Context<Self>) {
        let themes = builtin_all_themes();
        if themes.is_empty() {
            return;
        }
        let cur = themes
            .iter()
            .position(|t| t.name == self.state.active_theme_name)
            .unwrap_or(0);
        let next = themes[(cur + 1) % themes.len()].clone();
        let name = next.name.clone();
        self.apply_named_theme(next, cx);
        self.state.push_notification(
            NotificationLevel::Info,
            "Theme switched",
            format!("Active theme: {name}"),
        );
        cx.notify();
    }

    /// Updates UI font size (`12px`–`18px`) and live-applies it to GPUI's global `Theme`.
    pub fn set_ui_font_px(&mut self, px_size: f32, cx: &mut Context<Self>) {
        self.state.set_ui_font_px(px_size);
        apply_typography_settings(
            self.state.prose_size_px,
            self.state.code_size_px,
            self.state.ui_font_scale,
            cx,
        );
        self.persist_preferences();
        cx.notify();
    }

    /// Updates global UI zoom factor (`0.85..=1.40`, i.e. `85%`–`140%`), live-applies
    /// typography scaling, and persists preferences.
    pub fn set_ui_font_scale(&mut self, scale: f32, cx: &mut Context<Self>) {
        self.state.set_ui_font_scale(scale);
        apply_typography_settings(
            self.state.prose_size_px,
            self.state.code_size_px,
            self.state.ui_font_scale,
            cx,
        );
        self.persist_preferences();
        cx.notify();
    }

    /// Steps global UI zoom factor by `delta` (`±0.05`), rounding to the nearest `5%`
    /// increment and clamping to `0.85..=1.40`.
    pub fn step_ui_font_scale(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.state.step_ui_font_scale(delta);
        apply_typography_settings(
            self.state.prose_size_px,
            self.state.code_size_px,
            self.state.ui_font_scale,
            cx,
        );
        self.persist_preferences();
        cx.notify();
    }

    /// Updates base prose font size (`12.0..=20.0 px`) live and persists preferences.
    pub fn set_prose_size_px(&mut self, px_size: f32, cx: &mut Context<Self>) {
        self.state.prose_size_px = if px_size.is_finite() {
            px_size.clamp(12.0, 20.0)
        } else {
            14.0
        };
        apply_typography_settings(
            self.state.prose_size_px,
            self.state.code_size_px,
            self.state.ui_font_scale,
            cx,
        );
        self.persist_preferences();
        cx.notify();
    }

    /// Updates base code/monospace font size (`11.0..=18.0 px`) live and persists preferences.
    pub fn set_code_size_px(&mut self, px_size: f32, cx: &mut Context<Self>) {
        self.state.code_size_px = if px_size.is_finite() {
            px_size.clamp(11.0, 18.0)
        } else {
            13.0
        };
        apply_typography_settings(
            self.state.prose_size_px,
            self.state.code_size_px,
            self.state.ui_font_scale,
            cx,
        );
        self.persist_preferences();
        cx.notify();
    }

    /// Updates reading line height (`1.30..=1.90`) live and persists preferences.
    pub fn set_line_height(&mut self, line_height: f32, cx: &mut Context<Self>) {
        self.state.line_height = if line_height.is_finite() {
            (line_height.clamp(1.3, 1.9) * 100.0).round() / 100.0
        } else {
            1.55
        };
        self.persist_preferences();
        cx.notify();
    }

    /// Switches the interface language live and persists preferences.
    pub fn set_language(
        &mut self,
        language: UiLocale,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.language = language;
        self.apply_language(window, cx);
        self.persist_preferences();
        cx.notify();
    }

    /// Applies the chosen language to everything that does not read it while
    /// rendering: the labels of the `gpui-kit` components, windows opened later, and
    /// the placeholders of inputs that already exist.
    fn apply_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let l = self.state.language;
        crate::i18n::set_active_language(l, cx);

        for (input, key) in [
            (Some(&self.sidebar_search_input), "placeholder-search"),
            (self.quick_ask_input.as_ref(), "placeholder-quick-ask"),
            (self.palette_input.as_ref(), "placeholder-palette"),
            (self.model_picker_input.as_ref(), "placeholder-model-filter"),
            (
                self.global_search_input.as_ref(),
                "placeholder-global-search",
            ),
            (self.in_chat_find_input.as_ref(), "placeholder-find"),
            (self.new_folder_input.as_ref(), "placeholder-folder-name"),
            (self.rename_input.as_ref(), "placeholder-rename"),
        ] {
            if let Some(input) = input {
                input.update(cx, |s, cx| s.set_placeholder(l.t(key), window, cx));
            }
        }
        for (input, key) in [
            (Some(&self.composer_input), "placeholder-composer"),
            (
                self.arena_composer_input.as_ref(),
                "placeholder-arena-composer",
            ),
        ] {
            if let Some(input) = input {
                input.update(cx, |s, cx| s.set_placeholder(l.t(key), window, cx));
            }
        }
    }

    /// Toggles Reduced Motion mode live and persists preferences.
    pub fn set_reduced_motion(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.state.reduced_motion = enabled;
        self.persist_preferences();
        cx.notify();
    }

    /// Toggles Always-Visible Focus Rings live and persists preferences.
    pub fn set_always_visible_focus_rings(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.state.always_visible_focus_rings = enabled;
        crate::theme::set_always_visible_focus_rings_global(enabled, cx);
        self.persist_preferences();
        cx.notify();
    }

    /// Cycles keyboard focus across major workspace regions (`F6` / `Shift+F6`):
    /// Sidebar → Thread → MCP request, if one is shown → Composer → Inspector.
    ///
    /// Does nothing while an overlay is open: the regions are behind it, and focus must not leave it.
    pub fn cycle_pane_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_modal_overlay_open() {
            return;
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum PaneRegion {
            Sidebar,
            Thread,
            Request,
            Composer,
            Inspector,
        }

        let mut regions = Vec::with_capacity(5);
        if !self.state.sidebar_collapsed {
            regions.push(PaneRegion::Sidebar);
        }
        regions.push(PaneRegion::Thread);
        if self.has_elicitation_card() {
            regions.push(PaneRegion::Request);
        }
        regions.push(PaneRegion::Composer);
        if !self.state.inspector_collapsed {
            regions.push(PaneRegion::Inspector);
        }
        if regions.is_empty() {
            return;
        }

        let current_idx = if self.sidebar_list_focus.is_focused(window) {
            regions.iter().position(|r| *r == PaneRegion::Sidebar)
        } else if self.thread_focus.is_focused(window) {
            regions.iter().position(|r| *r == PaneRegion::Thread)
        } else if self.elicitation_focus.contains_focused(window, cx) {
            regions.iter().position(|r| *r == PaneRegion::Request)
        } else if self.inspector_focus.is_focused(window) {
            regions.iter().position(|r| *r == PaneRegion::Inspector)
        } else if self
            .composer_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            regions.iter().position(|r| *r == PaneRegion::Composer)
        } else {
            None
        };

        let len = regions.len();
        let next_idx = match current_idx {
            Some(i) if forward => (i + 1) % len,
            Some(i) => (i + len - 1) % len,
            None if forward => self.pane_cycle_index % len,
            None => (len - 1).saturating_sub(self.pane_cycle_index % len),
        };
        self.pane_cycle_index = (next_idx + 1) % len;

        match regions[next_idx] {
            PaneRegion::Sidebar => self.sidebar_list_focus.focus(window, cx),
            PaneRegion::Thread => self.thread_focus.focus(window, cx),
            PaneRegion::Request => self.elicitation_focus.focus(window, cx),
            PaneRegion::Composer => {
                self.composer_input.update(cx, |s, cx| s.focus(window, cx));
            }
            PaneRegion::Inspector => self.inspector_focus.focus(window, cx),
        }
        cx.notify();
    }

    /// Updates composer send behavior (`EnterSends` vs `ModEnterSends`) live on both textareas.
    pub fn set_send_mode(&mut self, mode: SendMode, cx: &mut Context<Self>) {
        self.state.send_mode = mode;
        let submit_on_enter = mode == SendMode::EnterSends;
        self.composer_input
            .update(cx, |s, cx| s.set_submit_on_enter(submit_on_enter, cx));
        if let Some(arena_input) = &self.arena_composer_input {
            arena_input.update(cx, |s, cx| s.set_submit_on_enter(submit_on_enter, cx));
        }
        self.persist_preferences();
        cx.notify();
    }

    /// Toggles local Knowledge Base RAG retrieval on/off for outgoing messages and persists it.
    pub(crate) fn toggle_knowledge_rag(&mut self, cx: &mut Context<Self>) {
        self.state.knowledge_rag_enabled = !self.state.knowledge_rag_enabled;
        self.persist_preferences();
        cx.notify();
    }

    /// Turns a knowledge folder on or off for the open conversation only.
    pub(crate) fn set_knowledge_folder_active(
        &mut self,
        folder_id: &str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(command) = self.state.set_knowledge_folder_active(folder_id, enabled) {
            self.emit_command(command);
        }
        cx.notify();
    }

    /// Applies an [`AssistantPreset`] that the user picked, synchronizes Inspector sliders & max-tokens input (#29)
    /// and saves the choice. Changes nothing until everything is loaded, and says so.
    pub fn apply_preset_and_sync(
        &mut self,
        preset: &AssistantPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_choice_while_loading(cx) {
            return;
        }
        self.state.pick_preset(preset);
        self.save_applied_preset(preset.id, window, cx);
    }

    /// Saves a preset that was just applied.
    fn save_applied_preset(
        &mut self,
        preset_id: PresetId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_model_param_widgets(window, cx);
        self.save_preset_pick(preset_id);
        self.refuse_undecided_provider(cx);
    }

    /// Tells the user that a preset or model cannot be chosen yet. Returns `true` in that case,
    /// and the caller must not change anything.
    pub(crate) fn refuse_choice_while_loading(&mut self, cx: &mut Context<Self>) -> bool {
        self.refuse_while_loading("Choice Not Applied", NOTHING_CHANGED, cx)
    }

    /// Refuses to save a preset that names a provider while only the built-in ones are known.
    fn refuse_preset_while_loading(&mut self, cx: &mut Context<Self>) -> bool {
        self.refuse_while_loading("Preset Not Saved", NOTHING_SAVED, cx)
    }

    fn refuse_while_loading(
        &mut self,
        title: &str,
        consequence: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(message) = self.state.loading_message(consequence) else {
            return false;
        };
        self.state
            .push_notification(NotificationLevel::Warning, title, message);
        cx.notify();
        true
    }

    /// Tells the user what to set up when no provider could be chosen for the selected
    /// model. Returns `true` in that case, and the caller must not send anything.
    pub(crate) fn refuse_undecided_provider(&mut self, cx: &mut Context<Self>) -> bool {
        let provider_id = self.state.active_provider_id;
        let Some(message) = self.state.undecided_provider_message(provider_id) else {
            return false;
        };
        self.ask_for_provider(message, cx);
        true
    }

    /// Synchronizes `temp_slider`, `top_p_slider`, and any materialized Inspector inputs with `state.model_params`.
    pub(crate) fn sync_model_param_widgets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let temp = self.state.model_params.temperature.unwrap_or(0.7);
        let top_p = self
            .state
            .model_params
            .top_p
            .unwrap_or(TOP_P_SLIDER_WHEN_OFF);

        self.temp_slider
            .update(cx, |slider, cx| slider.set_value(temp, window, cx));
        self.top_p_slider
            .update(cx, |slider, cx| slider.set_value(top_p, window, cx));
        if let Some(max_tokens_input) = &self.max_tokens_input {
            let max_tokens_input = max_tokens_input.clone();
            let shown_max_tokens = parse_max_tokens(&max_tokens_input.read(cx).value());
            // Unfinished text such as "0" is judged when the edit ends, not by a save elsewhere.
            let max_tokens_unfinished = shown_max_tokens.is_none()
                && max_tokens_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window);
            if shown_max_tokens != Some(self.state.model_params.max_tokens)
                && !max_tokens_unfinished
            {
                // The value came from elsewhere and replaces the text, which ends the edit.
                self.max_tokens_before_edit = None;
                let max_tokens = self.max_tokens_text();
                max_tokens_input.update(cx, |input, cx| input.set_value(max_tokens, window, cx));
            }
        }
        if let Some(sys_input) = &self.inspector_system_prompt_input {
            // Someone who has just emptied the editor to write a new prompt must not get the
            // preset's text back under the cursor.
            if self.state.model_params.system_prompt.is_none()
                && sys_input.read(cx).value().trim().is_empty()
                && sys_input.read(cx).focus_handle(cx).is_focused(window)
            {
                return;
            }
            let sys_prompt = self.state.editable_system_prompt();
            if sys_input.read(cx).value() != sys_prompt {
                sys_input.update(cx, |input, cx| input.set_value(sys_prompt, window, cx));
            }
        }
    }

    /// Synchronizes `provider_key_inputs` and `provider_url_inputs` by [`ProviderId`] so multiple
    /// `OpenAiCompatible` provider instances coexist cleanly without clobbering each other.
    ///
    /// This replaces typed base URLs with the saved ones, so call it only after the provider list
    /// changes. It never creates inputs: the engine sends the provider list to every window at
    /// startup, long before anyone opens Settings. Rendering the Providers tab creates the missing
    /// ones from the current list through [`Self::ensure_provider_inputs`].
    pub(crate) fn sync_provider_url_widgets(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_ids: HashSet<ProviderId> = self.state.providers.iter().map(|c| c.id).collect();
        self.provider_key_inputs
            .retain(|id, _| active_ids.contains(id));
        self.provider_url_inputs
            .retain(|id, _| active_ids.contains(id));
        self.provider_price_inputs
            .retain(|id, _| active_ids.contains(id));

        let key_placeholder = self.state.provider_api_key_placeholder();
        for cfg in &self.state.providers {
            if let Some(key_input) = self.provider_key_inputs.get(&cfg.id) {
                key_input.update(cx, |input, cx| {
                    input.set_placeholder(key_placeholder, window, cx);
                });
            }

            if let Some(url_input) = self.provider_url_inputs.get(&cfg.id)
                && url_input.read(cx).value().as_ref() != cfg.base_url.as_str()
            {
                let target_url = cfg.base_url.clone();
                url_input.update(cx, |input, cx| input.set_value(target_url, window, cx));
            }
        }
    }

    /// Shows the saved price of every card.
    pub(crate) fn sync_provider_price_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for cfg in &self.state.providers {
            let Some(inputs) = self.provider_price_inputs.get(&cfg.id) else {
                continue;
            };
            for (input, text) in inputs.iter().zip(self.state.provider_price_texts(cfg)) {
                if input.read(cx).value().as_ref() != text.as_str() {
                    input.update(cx, |input, cx| input.set_value(text, window, cx));
                }
            }
        }
    }

    /// Saves the price typed into the card, which now points to `base_url`.
    ///
    /// A price belongs to one server. If the user changes the address but not the price, the
    /// price is removed and has to be entered again.
    pub(crate) fn save_provider_price(
        &mut self,
        card: &ProviderConfig,
        base_url: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(inputs) = self.provider_price_inputs.get(&card.id) else {
            return;
        };
        let texts = [0, 1].map(|i| inputs[i].read(cx).value().trim().to_owned());
        let updated = ProviderConfig {
            base_url: base_url.to_owned(),
            ..card.clone()
        };
        let saved_texts = self.state.provider_price_texts(card);
        let is_other_server = !self
            .state
            .provider_prices
            .iter()
            .any(|p| p.applies_to(card) && p.applies_to(&updated));
        if texts == saved_texts && !is_other_server {
            return;
        }
        let rates = if texts == saved_texts || texts.iter().all(String::is_empty) {
            None
        } else {
            let price = match (texts[0].parse(), texts[1].parse()) {
                (Ok(input), Ok(output)) => Some(ProviderPrice {
                    provider_id: card.id,
                    base_url: base_url.to_owned(),
                    rates: shale_core::ModelPricing::new(input, output),
                }),
                _ => None,
            };
            let Some(price) = price.filter(ProviderPrice::is_valid) else {
                self.state.push_notification(
                    NotificationLevel::Warning,
                    "Price Not Saved",
                    "Enter both prices in USD per million tokens, for example 0 and 0 for a server that costs nothing. The highest price is 100000.",
                );
                self.ensure_toast_timer(cx);
                return;
            };
            Some(price.rates)
        };
        if rates.is_none()
            && !self
                .state
                .provider_prices
                .iter()
                .any(|p| p.provider_id == card.id)
        {
            return;
        }
        self.emit_command(AppCommand::SetProviderPrice {
            provider_id: card.id,
            base_url: base_url.to_owned(),
            rates,
        });
    }

    /// Synchronizes credential input placeholders across Providers and MCP forms whenever the
    /// active secret store switches between persistent OS keychain and volatile session memory.
    pub(crate) fn sync_secret_store_placeholders(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key_placeholder = self.state.provider_api_key_placeholder();
        for key_input in self.provider_key_inputs.values() {
            key_input.update(cx, |input, cx| {
                input.set_placeholder(key_placeholder, window, cx);
            });
        }
        self.sync_mcp_secret_value_placeholders(window, cx);
    }

    /// Saved transport of the MCP server in the edit form, if there is one.
    fn edited_mcp_transport(&self) -> Option<&McpTransport> {
        let id = self.editing_mcp_server_id.as_deref()?;
        self.state
            .mcp_servers
            .iter()
            .find(|(cfg, _)| cfg.id == id)
            .map(|(cfg, _)| &cfg.transport)
    }

    /// What the MCP form currently does with saved secrets.
    pub(crate) fn mcp_secrets_form(&self, cx: &Context<Self>) -> McpSecretsForm {
        let Some(saved) = self.edited_mcp_transport() else {
            return McpSecretsForm::Add;
        };
        match (saved, self.mcp_form_transport) {
            (McpTransport::Stdio { .. }, McpFormTransport::Stdio)
            | (McpTransport::Http { .. }, McpFormTransport::Http) => {
                let is_other = self
                    .mcp_transport_in_form(cx)
                    .is_some_and(|entered| is_other_server(saved, &entered));
                if is_other {
                    McpSecretsForm::EditOtherServer
                } else {
                    McpSecretsForm::Edit
                }
            }
            _ => McpSecretsForm::EditOtherTransport,
        }
    }

    /// The transport as entered in the MCP form, or `None` without a command.
    fn mcp_transport_in_form(&self, cx: &Context<Self>) -> Option<McpTransport> {
        let inputs = self.mcp_editor_inputs.as_ref()?;
        let target = inputs.cmd.read(cx).value();
        let secrets = self.collect_mcp_secret_rows(cx);
        if self.mcp_form_transport == McpFormTransport::Http {
            return Some(McpTransport::Http {
                url: target.trim().to_owned(),
                headers: secrets,
            });
        }
        let mut parts = split_mcp_args(target.trim());
        if parts.is_empty() {
            return None;
        }
        let command = parts.remove(0);
        parts.extend(split_mcp_args(inputs.args.read(cx).value().trim()));
        Some(McpTransport::Stdio {
            command,
            args: parts,
            env: secrets,
        })
    }

    /// Updates what each MCP secret row says about leaving its value blank.
    fn sync_mcp_secret_value_placeholders(&self, window: &mut Window, cx: &mut Context<Self>) {
        let saved_secrets = match (self.mcp_secrets_form(cx), self.edited_mcp_transport()) {
            (McpSecretsForm::Edit, Some(transport)) => Some(mcp_transport_secrets(transport)),
            _ => None,
        };
        for row in &self.mcp_secret_rows {
            // The store keeps a secret by the name that is in the form when saving.
            let key = row.key_input.read(cx).value().trim().to_owned();
            let renamed = row.saved_key.as_ref().is_some_and(|saved| *saved != key);
            // A server from a library file names secrets that nobody has entered yet.
            let is_saved = saved_secrets
                .and_then(|saved| saved.get(&key))
                .is_some_and(|value| value != REDACTED_PLACEHOLDER);
            let blank = if !renamed && is_saved {
                McpBlankValue::KeepsSaved
            } else if row.saved_key.is_some() {
                McpBlankValue::NotCarriedOver
            } else {
                McpBlankValue::New
            };
            let placeholder = self.state.mcp_secret_value_placeholder(blank);
            row.value_input.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx);
            });
        }
    }

    /// Names of saved MCP secrets that saving the form would delete because their
    /// row has another name now and no value to store under it.
    fn renamed_mcp_secrets_without_value(&self, cx: &Context<Self>) -> Vec<String> {
        if !matches!(
            self.mcp_secrets_form(cx),
            McpSecretsForm::Edit | McpSecretsForm::EditOtherServer
        ) {
            return Vec::new();
        }
        let Some(saved_secrets) = self.edited_mcp_transport().map(mcp_transport_secrets) else {
            return Vec::new();
        };
        self.mcp_secret_rows
            .iter()
            .filter_map(|row| {
                let saved_key = row.saved_key.as_ref()?;
                let key = row.key_input.read(cx).value();
                let key = key.trim();
                // A row without a name is not saved at all, whatever its value is.
                let has_no_value =
                    key.is_empty() || row.value_input.read(cx).value().trim().is_empty();
                (key != saved_key && has_no_value && saved_secrets.contains_key(saved_key))
                    .then(|| saved_key.clone())
            })
            .collect()
    }

    /// Installs a curated provider preset by emitting [`AppCommand::InstallProviderPreset`]
    /// and ensuring an independent [`ProviderId`]-keyed provider card exists immediately.
    pub(crate) fn apply_provider_preset(
        &mut self,
        preset: ProviderPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let account = format!("provider:{}", preset.id);
        let already_installed = self
            .state
            .providers
            .iter()
            .any(|c| c.base_url == preset.base_url || c.keychain_account == account);
        if !already_installed {
            self.state.providers.insert(
                0,
                ProviderConfig {
                    id: ProviderId::new(),
                    kind: ProviderKind::OpenAiCompatible,
                    display_name: preset.name.into(),
                    base_url: preset.base_url.into(),
                    enabled: true,
                    keychain_account: account,
                },
            );
            self.sync_provider_url_widgets(window, cx);
        }
        self.emit_command(AppCommand::InstallProviderPreset {
            preset_id: preset.id.into(),
        });
        self.state.push_notification(
            NotificationLevel::Success,
            format!("{} preset installed", preset.name),
            format!("Endpoint ready at {}", preset.base_url),
        );
        cx.notify();
    }

    /// Triggers concurrent loopback probing for Ollama, LM Studio, vLLM, llama.cpp, and peers.
    pub(crate) fn trigger_local_runtime_discovery(&mut self, cx: &mut Context<Self>) {
        self.state.local_discovery_in_progress = true;
        self.emit_command(AppCommand::DiscoverLocalRuntimes);
        cx.notify();
    }

    /// Creates a new sidebar folder from `new_folder_input` via [`AppCommand::CreateFolder`].
    pub(crate) fn submit_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.new_folder_input.clone() else {
            return;
        };
        let name = input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        input.update(cx, |s, cx| s.set_value("", window, cx));
        self.state.creating_folder = false;
        let next_order = self
            .state
            .folders
            .iter()
            .map(|f| f.sort_order)
            .max()
            .map_or(0, |m| m.saturating_add(1));
        self.state
            .folders
            .push(Folder::new(name.clone(), next_order));
        self.state.bump_sidebar_generation();
        self.emit_command(AppCommand::CreateFolder { name });
        cx.notify();
    }

    /// Clears the sidebar filter and returns focus to its input so the user can type again.
    pub(crate) fn clear_sidebar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // `sync_live_input_values` copies the cleared value into the state on the next render.
        self.sidebar_search_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Starts the inline rename of a sidebar row, with its current name in the input.
    pub(crate) fn begin_sidebar_rename(
        &mut self,
        target: SidebarFocusTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (folder_id, conversation_id, name) = match target {
            SidebarFocusTarget::Folder(id) => {
                let folder = self.state.folders.iter().find(|f| f.id == id);
                (Some(id), None, folder.map(|f| f.name.clone()))
            }
            SidebarFocusTarget::Conversation(id) => {
                let conversation = self.state.conversations.iter().find(|c| c.id == id);
                (None, Some(id), conversation.map(|c| c.title.clone()))
            }
        };
        let Some(name) = name else {
            return;
        };
        self.state.renaming_folder_id = folder_id;
        self.state.renaming_conversation_id = conversation_id;
        let rename_input = self.ensure_rename_input(window, cx);
        rename_input.update(cx, |input, cx| {
            input.set_value(name, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Commits an inline rename for either a sidebar folder or conversation.
    pub(crate) fn submit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The input disappears, so give its focus back to the list for the arrow keys.
        self.sidebar_list_focus.focus(window, cx);
        let Some(input) = self.rename_input.clone() else {
            return;
        };
        let new_title = input.read(cx).value().trim().to_owned();
        if new_title.is_empty() {
            self.state.renaming_folder_id = None;
            self.state.renaming_conversation_id = None;
            cx.notify();
            return;
        }
        input.update(cx, |s, cx| s.set_value("", window, cx));
        if let Some(folder_id) = self.state.renaming_folder_id.take() {
            if let Some(folder) = self.state.folders.iter_mut().find(|f| f.id == folder_id) {
                folder.name = new_title.clone();
            }
            self.state.bump_sidebar_generation();
            self.emit_command(AppCommand::RenameFolder {
                folder_id,
                name: new_title,
            });
        } else if let Some(conversation_id) = self.state.renaming_conversation_id.take() {
            if let Some(conv) = self
                .state
                .conversations
                .iter_mut()
                .find(|c| c.id == conversation_id)
            {
                conv.title = new_title.clone();
            }
            if let Some(tree) = &mut self.state.active_tree
                && tree.conversation().id == conversation_id
            {
                tree.conversation_mut().title = new_title.clone();
            }
            self.state.active_thread_menu_id = None;
            self.state.bump_sidebar_generation();
            self.emit_command(AppCommand::RenameConversation {
                conversation_id,
                title: new_title,
            });
        }
        cx.notify();
    }

    /// Emits [`AppCommand::AddKnowledgeFolder`] for the path typed in `knowledge_folder_input`.
    pub(crate) fn submit_add_knowledge_folder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.ensure_knowledge_folder_input(window, cx);
        let path = input.read(cx).value().trim().to_owned();
        if path.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Folder path required",
                "Enter a local directory path to index for RAG.",
            );
            cx.notify();
            return;
        }
        input.update(cx, |s, cx| s.set_value("", window, cx));
        self.emit_command(AppCommand::AddKnowledgeFolder { path: path.clone() });
        self.state.push_notification(
            NotificationLevel::Info,
            "Indexing knowledge folder",
            format!("Queued {path} for local knowledge indexing."),
        );
        cx.notify();
    }

    /// Returns the embedding endpoint and model as currently typed, or the saved values while the
    /// Data tab has not been opened and its inputs do not exist yet.
    fn typed_knowledge_embedding_fields(&self, cx: &Context<Self>) -> (String, String) {
        let endpoint = self
            .knowledge_embed_endpoint_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_owned())
            .unwrap_or_else(|| self.state.knowledge_embeddings.endpoint_url.clone());
        let model = self
            .knowledge_embed_model_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_owned())
            .unwrap_or_else(|| self.state.knowledge_embeddings.model.clone());
        (endpoint, model)
    }

    /// Requests a test of the embedding endpoint and model as currently typed,
    /// without saving them. The engine reports the result as a notification.
    pub(crate) fn test_knowledge_embedding_settings(&mut self, cx: &mut Context<Self>) {
        let (endpoint_url, model) = self.typed_knowledge_embedding_fields(cx);
        let mut config = shale_core::KnowledgeEmbeddingConfig {
            enabled: true,
            endpoint_url,
            model,
        };
        config.sanitize();
        if config.is_configured() {
            self.state.push_notification(
                NotificationLevel::Info,
                "Testing embeddings",
                format!("Requesting a test vector from {}.", config.model),
            );
            self.emit_command(AppCommand::TestKnowledgeEmbeddings { config });
        } else {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Embeddings endpoint required",
                "Enter an endpoint URL and a model name to test.",
            );
        }
        cx.notify();
    }

    /// Saves the optional semantic embedding endpoint and model inputs to persisted preferences.
    pub(crate) fn save_knowledge_embedding_settings(&mut self, cx: &mut Context<Self>) {
        let (endpoint, model) = self.typed_knowledge_embedding_fields(cx);
        self.state.knowledge_embeddings.endpoint_url = endpoint;
        self.state.knowledge_embeddings.model = model;
        self.state.knowledge_embeddings.sanitize();
        self.persist_preferences();
        self.state.push_notification(
            NotificationLevel::Success,
            "Knowledge embedding settings saved",
            if self.state.knowledge_embeddings.is_configured() {
                format!(
                    "Semantic embeddings configured ({}). Reindex folders to populate semantic vectors.",
                    self.state.knowledge_embeddings.model
                )
            } else {
                "Using built-in lexical BM25 + hashed feature-vector retrieval.".into()
            },
        );
        cx.notify();
    }

    /// Emits [`AppCommand::ImportAuto`] for universal 8-format chat archive migration.
    pub(crate) fn submit_import_auto(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.ensure_import_path_input(window, cx);
        let source_path = input.read(cx).value().trim().to_owned();
        if source_path.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Import path required",
                "Enter the path to a ChatGPT, Claude, Cherry Studio, Chatbox, Open WebUI, Shale JSON, Markdown, or JSONL export.",
            );
            cx.notify();
            return;
        }
        input.update(cx, |s, cx| s.set_value("", window, cx));
        self.emit_command(AppCommand::ImportAuto { source_path });
        cx.notify();
    }

    /// Emits [`AppCommand::ImportExternalConfig`] for Claude Desktop / Cursor / VS Code / Zed / Continue configs.
    pub(crate) fn submit_import_external_config(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.ensure_external_config_path_input(window, cx);
        let source_path = input.read(cx).value().trim().to_owned();
        if source_path.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Config path required",
                "Enter the path to a Claude Desktop, Cursor, VS Code, Zed, or Continue config.",
            );
            cx.notify();
            return;
        }
        input.update(cx, |s, cx| s.set_value("", window, cx));
        self.emit_command(AppCommand::ImportExternalConfig { source_path });
        cx.notify();
    }

    /// Emits [`AppCommand::EnableSync`] and clears the passphrase field.
    ///
    /// While sync is on, the folder is fixed and only the passphrase is asked
    /// for, which restores a key that is missing from the OS keychain.
    pub(crate) fn submit_enable_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (folder_input, passphrase_input) = self.ensure_sync_inputs(window, cx);
        let folder_path = match &self.state.sync_status.folder_path {
            Some(current) => current.clone(),
            None => folder_input.read(cx).value().trim().to_owned(),
        };
        let passphrase = SecretKey::new(passphrase_input.read(cx).value().to_string());
        if folder_path.is_empty() || passphrase.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Folder and passphrase required",
                "Enter the full path of a folder that all your devices share, and a passphrase.",
            );
            cx.notify();
            return;
        }
        passphrase_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.emit_command(AppCommand::EnableSync {
            folder_path,
            passphrase,
        });
        cx.notify();
    }

    /// Resets the Settings -> Presets editor form to "create new preset" mode.
    pub(crate) fn reset_preset_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_preset_id = None;
        self.preset_editor_hotkey_slot = None;
        self.preset_editor_provider = None;
        self.preset_editor_instance = None;
        self.preset_editor_reasoning_effort = None;
        self.preset_editor_tools_enabled = true;
        self.preset_editor_mcp_servers.clear();
        if let Some(inputs) = &self.preset_editor_inputs {
            inputs.name.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.desc.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.icon.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.model.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.temp.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.top_p.update(cx, |s, cx| s.set_value("", window, cx));
            inputs
                .max_tokens
                .update(cx, |s, cx| s.set_value("", window, cx));
            inputs
                .prompt
                .update(cx, |s, cx| s.set_value("", window, cx));
        }
        cx.notify();
    }

    /// Returns whether the user has nothing in the preset editor that could get lost.
    fn is_preset_editor_empty(&self, cx: &Context<Self>) -> bool {
        self.editing_preset_id.is_none()
            && self.preset_editor_inputs.as_ref().is_none_or(|i| {
                [
                    &i.name,
                    &i.desc,
                    &i.icon,
                    &i.model,
                    &i.temp,
                    &i.top_p,
                    &i.max_tokens,
                ]
                .into_iter()
                .all(|input| input.read(cx).value().is_empty())
                    && i.prompt.read(cx).value().is_empty()
            })
    }

    /// Populates the Settings -> Presets editor form for editing an existing preset.
    pub(crate) fn start_edit_preset(
        &mut self,
        preset: &AssistantPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.fill_preset_editor(preset, window, cx);
        if let Some(inputs) = &self.preset_editor_inputs {
            inputs.name.update(cx, |s, cx| s.focus(window, cx));
        }
    }

    /// Shows `preset` in the preset editor without moving the keyboard focus there.
    fn fill_preset_editor(
        &mut self,
        preset: &AssistantPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_preset_id = Some(preset.id);
        self.preset_editor_hotkey_slot = preset.hotkey_slot;
        self.preset_editor_provider = preset.default_provider;
        self.preset_editor_instance = preset.default_instance.clone();
        self.preset_editor_reasoning_effort = preset.default_params.reasoning_effort;
        self.preset_editor_tools_enabled = preset.default_params.tools_enabled;
        self.preset_editor_mcp_servers = preset.enabled_mcp_servers.clone();
        self.ensure_preset_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let inputs = self
            .preset_editor_inputs
            .as_ref()
            .expect("preset editor inputs initialized");
        inputs
            .name
            .update(cx, |s, cx| s.set_value(preset.name.clone(), window, cx));
        inputs.desc.update(cx, |s, cx| {
            s.set_value(preset.description.clone(), window, cx)
        });
        inputs
            .icon
            .update(cx, |s, cx| s.set_value(preset.icon.clone(), window, cx));
        inputs.model.update(cx, |s, cx| {
            s.set_value(preset.default_model.clone().unwrap_or_default(), window, cx)
        });
        inputs.temp.update(cx, |s, cx| {
            s.set_value(
                preset
                    .default_params
                    .temperature
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        inputs.top_p.update(cx, |s, cx| {
            s.set_value(
                preset
                    .default_params
                    .top_p
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        inputs.max_tokens.update(cx, |s, cx| {
            s.set_value(
                preset
                    .default_params
                    .max_tokens
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        inputs.prompt.update(cx, |s, cx| {
            s.set_value(preset.system_prompt.clone(), window, cx)
        });
        cx.notify();
    }

    /// Duplicates an existing preset into a new custom preset and opens it for editing.
    pub(crate) fn duplicate_preset(
        &mut self,
        preset: &AssistantPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut copy = preset.clone();
        copy.id = PresetId::new();
        copy.name = format!("{} (Copy)", preset.name);
        copy.default_params.local_only = preset.stays_local();
        copy.hotkey_slot = None;
        self.state.presets.push(copy.clone());
        self.emit_command(AppCommand::SavePreset {
            preset: copy.clone(),
        });
        self.start_edit_preset(&copy, window, cx);
        self.state.push_notification(
            NotificationLevel::Success,
            "Preset duplicated",
            format!("Created copy \"{}\".", copy.name),
        );
        cx.notify();
    }

    /// Restores built-in presets to their shipped defaults without removing custom presets.
    ///
    /// The bound MCP servers and shortcuts of existing presets stay. The defaults bind no
    /// server and use slots 1 to 5, so restoring them would lift limits the user relies on
    /// and take shortcuts from other presets.
    pub(crate) fn reset_builtin_presets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let builtins = builtin_presets();
        let restored_count = builtins.len();
        for mut builtin in builtins {
            let presets = &self.state.presets;
            if let Some(current) = presets.iter().find(|p| p.id == builtin.id) {
                builtin
                    .enabled_mcp_servers
                    .clone_from(&current.enabled_mcp_servers);
                builtin.hotkey_slot = current.hotkey_slot;
            } else if presets.iter().any(|p| p.hotkey_slot == builtin.hotkey_slot) {
                // A deleted built-in returns without its shortcut if that is in use now.
                builtin.hotkey_slot = None;
            }
            self.state.store_preset(builtin.clone());
            self.emit_command(AppCommand::SavePreset { preset: builtin });
        }
        self.sync_model_param_widgets(window, cx);
        self.persist_preferences();
        self.state.push_notification(
            NotificationLevel::Success,
            "Built-in presets restored",
            format!(
                "Restored {restored_count} default presets. Bound MCP servers and shortcuts were not changed."
            ),
        );
        cx.notify();
    }

    /// Deletes a preset. If it was active, its prompt and parameters stop applying as well.
    pub(crate) fn delete_preset(
        &mut self,
        preset_id: PresetId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_active = self.state.default_selection().preset_id == Some(preset_id);
        self.state.remove_preset(preset_id);
        if self.editing_preset_id == Some(preset_id) {
            self.editing_preset_id = None;
        }
        self.emit_command(AppCommand::DeletePreset { preset_id });
        if was_active {
            self.sync_model_param_widgets(window, cx);
            self.persist_preferences();
        }
        cx.notify();
    }

    /// Saves a new or edited custom [`AssistantPreset`] via [`AppCommand::SavePreset`].
    pub(crate) fn submit_save_custom_preset(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_preset_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let inputs = self
            .preset_editor_inputs
            .as_ref()
            .expect("preset editor inputs initialized");
        let name = inputs.name.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Preset name required",
                "Enter a name for the custom preset.",
            );
            cx.notify();
            return;
        }
        let desc = inputs.desc.read(cx).value().trim().to_owned();
        let icon = inputs.icon.read(cx).value().trim().to_owned();
        let model_raw = inputs.model.read(cx).value().trim().to_owned();
        let temp_raw = inputs.temp.read(cx).value().trim().to_owned();
        let temp = if temp_raw.is_empty() {
            None
        } else {
            match temp_raw
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite() && (0.0..=2.0).contains(v))
            {
                Some(v) => Some(v),
                None => {
                    self.state.push_notification(
                        NotificationLevel::Warning,
                        "Invalid temperature",
                        "Temperature must be a number between 0.0 and 2.0 (or leave blank).",
                    );
                    cx.notify();
                    return;
                }
            }
        };
        let top_p_raw = inputs.top_p.read(cx).value().trim().to_owned();
        let top_p = if top_p_raw.is_empty() {
            None
        } else {
            match top_p_raw
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
            {
                Some(v) => Some(v),
                None => {
                    self.state.push_notification(
                        NotificationLevel::Warning,
                        "Invalid top-p",
                        "Top-p must be a number between 0.0 and 1.0 (or leave blank).",
                    );
                    cx.notify();
                    return;
                }
            }
        };
        let max_tokens_raw = inputs.max_tokens.read(cx).value().trim().to_owned();
        let Some(max_tokens) = parse_max_tokens(&max_tokens_raw) else {
            self.warn_invalid_max_tokens(cx);
            return;
        };
        let prompt = inputs.prompt.read(cx).value().trim().to_owned();

        if self.preset_editor_provider.is_some() && self.refuse_preset_while_loading(cx) {
            return;
        }
        let is_editing = self.editing_preset_id.is_some();
        let preset_id = self.editing_preset_id.unwrap_or_default();
        let default_params = ModelParams {
            temperature: temp,
            top_p,
            max_tokens,
            reasoning_effort: self.preset_editor_reasoning_effort,
            system_prompt: None,
            tools_enabled: self.preset_editor_tools_enabled,
            // The form does not show this. A copy of "Local Private" keeps it.
            local_only: self
                .state
                .presets
                .iter()
                .any(|p| p.id == preset_id && p.default_params.local_only),
        };
        let mut preset = AssistantPreset {
            id: preset_id,
            name: name.clone(),
            description: if desc.is_empty() {
                "Custom assistant persona".into()
            } else {
                desc
            },
            icon: if icon.is_empty() { "bot".into() } else { icon },
            system_prompt: prompt,
            default_provider: self.preset_editor_provider,
            default_instance: self.preset_editor_instance.clone(),
            default_model: (!model_raw.is_empty()).then_some(model_raw),
            default_params,
            enabled_mcp_servers: self.preset_editor_mcp_servers.clone(),
            hotkey_slot: self.preset_editor_hotkey_slot,
        };
        // The new provider can end the promise.
        preset.default_params.local_only &= preset.stays_local();

        self.state.note_edited_preset(&preset);
        self.state.submitted_presets.push(preset.clone());
        self.state.store_preset(preset.clone());
        self.emit_command(AppCommand::SavePreset { preset });
        if self.state.active_preset_id == Some(preset_id) {
            self.sync_model_param_widgets(window, cx);
        }
        // The open chat can have another preset than new chats.
        if self.state.default_selection().preset_id == Some(preset_id) {
            self.persist_preferences();
        }
        self.reset_preset_editor(window, cx);
        self.state.push_notification(
            NotificationLevel::Success,
            if is_editing {
                "Preset updated"
            } else {
                "Preset saved"
            },
            format!("Saved preset \"{name}\"."),
        );
        cx.notify();
    }

    /// Toggles the inline Inspector System Prompt editor (expanding Inspector if collapsed).
    pub(crate) fn toggle_system_prompt_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.mode != AppMode::Chat {
            self.state.mode = AppMode::Chat;
        }
        let will_open =
            !self.state.inspector_system_prompt_open || self.effective_inspector_collapsed(window);
        if will_open {
            self.state.inspector_collapsed = false;
            self.state.artifact_pane.restore_inspector_on_close = false;
            self.state.inspector_user_pinned_open = true;
            self.state.inspector_system_prompt_open = true;
            self.ensure_max_tokens_input(window, cx);
            let sys_input = self.ensure_inspector_system_prompt_input(window, cx);
            self.sync_model_param_widgets(window, cx);
            sys_input.update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.sync_system_prompt_from_editor(cx);
            self.send_preference_changes();
            self.state.inspector_system_prompt_open = false;
        }
        cx.notify();
    }

    /// Resets the active thread's system prompt back to the active preset's default.
    pub(crate) fn reset_system_prompt_to_preset(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let preset_prompt = self
            .state
            .active_preset()
            .map(|p| p.system_prompt.clone())
            .filter(|s| !s.trim().is_empty());
        self.change_preference(
            shale_core::PreferenceChange::SystemPrompt(preset_prompt),
            cx,
        );
        self.sync_model_param_widgets(window, cx);
        self.state.push_notification(
            NotificationLevel::Info,
            "System prompt reset",
            "Restored active preset system prompt.",
        );
        cx.notify();
    }

    /// Saves the active inline system prompt as a new custom [`AssistantPreset`].
    pub(crate) fn save_system_prompt_as_new_preset(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sys_input = self.ensure_inspector_system_prompt_input(window, cx);
        let prompt = sys_input.read(cx).value().trim().to_owned();
        if prompt.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "System prompt empty",
                "Enter system prompt instructions before saving as a preset.",
            );
            cx.notify();
            return;
        }
        if self.refuse_preset_while_loading(cx) {
            return;
        }
        let base_name = self
            .state
            .nameable_preset()
            .map(|p| format!("{} (Custom)", p.name))
            .unwrap_or_else(|| "Custom System Preset".into());
        let preset = AssistantPreset {
            id: PresetId::new(),
            name: base_name.clone(),
            description: "Created from inline Inspector system prompt".into(),
            icon: "sparkles".into(),
            system_prompt: prompt,
            default_provider: Some(self.state.active_provider),
            default_instance: self.state.active_instance(),
            default_model: Some(self.state.active_model_id.clone()),
            default_params: self.state.model_params.clone(),
            // An empty list would give the copy the tools of every server.
            enabled_mcp_servers: self
                .state
                .active_preset()
                .map(|p| p.enabled_mcp_servers.clone())
                .unwrap_or_default(),
            hotkey_slot: None,
        };
        let pid = preset.id;
        self.state.presets.push(preset.clone());
        self.state.adopt_saved_preset(&preset);
        self.emit_command(AppCommand::SavePreset { preset });
        self.save_preset_pick(pid);
        self.sync_model_param_widgets(window, cx);
        self.state.push_notification(
            NotificationLevel::Success,
            "Saved as new preset",
            format!("Created and activated \"{base_name}\"."),
        );
        cx.notify();
    }

    /// Resets the Settings -> Prompts editor form to "create new prompt template" mode.
    pub(crate) fn reset_prompt_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_prompt_id = None;
        self.prompt_editor_category = PromptCategory::Custom;
        if let Some(inputs) = &self.prompt_editor_inputs {
            inputs.cmd.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.title.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.desc.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.body.update(cx, |s, cx| s.set_value("", window, cx));
        }
        cx.notify();
    }

    /// Loads an existing [`PromptTemplate`] into the Settings -> Prompts editor form.
    pub(crate) fn start_edit_prompt(
        &mut self,
        tpl: &PromptTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_prompt_id = Some(tpl.id.clone());
        self.prompt_editor_category = tpl.category;
        self.ensure_prompt_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let inputs = self
            .prompt_editor_inputs
            .as_ref()
            .expect("prompt editor inputs initialized");
        inputs
            .cmd
            .update(cx, |s, cx| s.set_value(tpl.command.clone(), window, cx));
        inputs
            .title
            .update(cx, |s, cx| s.set_value(tpl.title.clone(), window, cx));
        inputs
            .desc
            .update(cx, |s, cx| s.set_value(tpl.description.clone(), window, cx));
        inputs
            .body
            .update(cx, |s, cx| s.set_value(tpl.body.clone(), window, cx));
        inputs.title.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Validates and saves the current Settings -> Prompts editor form via [`AppCommand::SavePromptTemplate`].
    pub(crate) fn submit_save_prompt_template(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_prompt_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let inputs = self
            .prompt_editor_inputs
            .as_ref()
            .expect("prompt editor inputs initialized");
        let cmd = inputs.cmd.read(cx).value().trim().to_owned();
        let title = inputs.title.read(cx).value().trim().to_owned();
        let desc = inputs.desc.read(cx).value().trim().to_owned();
        let body = inputs.body.read(cx).value().trim().to_owned();

        let mut tpl = PromptTemplate::new(cmd, title, body);
        if let Some(ref existing_id) = self.editing_prompt_id {
            tpl.id = existing_id.clone();
            if let Some(prev) = self
                .state
                .prompt_library
                .all()
                .iter()
                .find(|t| &t.id == existing_id)
            {
                tpl.use_count = prev.use_count;
                tpl.is_builtin = prev.is_builtin;
                tpl.is_global = prev.is_global;
                tpl.tags = prev.tags.clone();
            }
        } else {
            if self.state.prompt_library.get(&tpl.command).is_some() {
                self.state.push_notification(
                    NotificationLevel::Warning,
                    "Duplicate slash command",
                    format!(
                        "{} is already in use. Edit the existing template or choose a different command.",
                        tpl.command
                    ),
                );
                cx.notify();
                return;
            }
            tpl.id = self
                .state
                .prompt_library
                .allocate_unique_id("custom", tpl.slug(), None);
        }
        tpl.description = desc;
        tpl.category = self.prompt_editor_category;

        if let Err(err) = tpl.validate() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Invalid prompt template",
                err.to_string(),
            );
            cx.notify();
            return;
        }
        let saved_cmd = tpl.command.clone();
        if let Err(err) = self.state.prompt_library.upsert(tpl.clone()) {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Invalid prompt template",
                err.to_string(),
            );
            cx.notify();
            return;
        }
        self.emit_command(AppCommand::SavePromptTemplate { template: tpl });
        self.reset_prompt_editor(window, cx);
        self.state.push_notification(
            NotificationLevel::Success,
            "Prompt template saved",
            format!("Saved {saved_cmd} to prompt library."),
        );
        cx.notify();
    }

    /// Exports the current prompt library to JSON in the Settings -> Prompts IO textarea and clipboard.
    pub(crate) fn export_prompts_to_json(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.state.prompt_library.export_json() {
            Ok(json) => {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(json.clone()));
                self.ensure_prompt_editor_inputs(window, cx);
                if let Some(inputs) = &self.prompt_editor_inputs {
                    inputs
                        .json_io
                        .update(cx, |s, cx| s.set_value(json, window, cx));
                }
                self.state.push_notification(
                    NotificationLevel::Success,
                    "Prompt library exported",
                    "Versioned JSON copied to clipboard and shown below.",
                );
            }
            Err(err) => {
                self.state.push_notification(
                    NotificationLevel::Error,
                    "Export failed",
                    err.to_string(),
                );
            }
        }
        cx.notify();
    }

    /// Imports prompt templates from the Settings -> Prompts IO textarea via [`AppCommand::ImportPromptTemplates`].
    pub(crate) fn import_prompts_from_json(
        &mut self,
        mode: PromptImportMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_prompt_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let json_io = self
            .prompt_editor_inputs
            .as_ref()
            .expect("prompt editor inputs initialized")
            .json_io
            .clone();
        let raw = json_io.read(cx).value().trim().to_owned();
        if raw.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Import JSON required",
                "Paste a PromptLibraryExport JSON payload before importing.",
            );
            cx.notify();
            return;
        }
        match self.state.prompt_library.import_json(&raw, mode) {
            Ok(_report) => {
                // Engine emits the authoritative "Prompt Library Imported" toast after SQLite persistence.
                self.emit_command(AppCommand::ImportPromptTemplates { json: raw, mode });
                json_io.update(cx, |s, cx| s.set_value("", window, cx));
            }
            Err(err) => {
                self.state.push_notification(
                    NotificationLevel::Error,
                    "Invalid prompt JSON",
                    err.to_string(),
                );
            }
        }
        cx.notify();
    }

    /// Creates a key + masked-value secret row for the MCP add/edit form.
    pub(crate) fn make_mcp_secret_row(
        key: &str,
        transport: McpFormTransport,
        is_existing: bool,
        val_placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> McpSecretRowInput {
        let key_placeholder = mcp_secret_key_placeholder(transport);
        let key_owned = key.to_owned();
        let key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(key_placeholder)
                .default_value(key_owned)
        });
        let value_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(val_placeholder)
                .masked(true)
        });
        let key_changes = cx.subscribe_in(
            &key_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.sync_mcp_secret_value_placeholders(window, cx);
                }
            },
        );
        McpSecretRowInput {
            key_input,
            value_input,
            saved_key: is_existing.then(|| key.to_owned()),
            _key_changes: key_changes,
        }
    }

    /// Appends a fresh empty key + masked-value row to the MCP secrets list.
    pub(crate) fn add_mcp_secret_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let row = Self::make_mcp_secret_row(
            "",
            self.mcp_form_transport,
            false,
            self.state.mcp_secret_value_placeholder(McpBlankValue::New),
            window,
            cx,
        );
        self.mcp_secret_rows.push(row);
        cx.notify();
    }

    /// Removes the MCP secret row at `idx` (leaving 0 rows if the user removes the last secret).
    pub(crate) fn remove_mcp_secret_row(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.mcp_secret_rows.len() {
            self.mcp_secret_rows.remove(idx);
            cx.notify();
        }
    }

    /// Collects non-empty keys and their masked values from [`Self::mcp_secret_rows`].
    fn collect_mcp_secret_rows(&self, cx: &Context<Self>) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        for row in &self.mcp_secret_rows {
            let key = row.key_input.read(cx).value().trim().to_owned();
            if key.is_empty() {
                continue;
            }
            let val = row.value_input.read(cx).value().trim().to_owned();
            map.insert(key, val);
        }
        map
    }

    /// Refreshes transport-specific placeholders on the MCP endpoint and existing secret key inputs
    /// without clearing user-typed values or modifying masked secret values.
    fn sync_mcp_form_transport_placeholders(
        &self,
        transport: McpFormTransport,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_placeholder = mcp_target_placeholder(transport);
        if let Some(inputs) = &self.mcp_editor_inputs {
            inputs.cmd.update(cx, |s, cx| {
                s.set_placeholder(target_placeholder, window, cx)
            });
        }
        let key_placeholder = mcp_secret_key_placeholder(transport);
        for row in &self.mcp_secret_rows {
            row.key_input
                .update(cx, |s, cx| s.set_placeholder(key_placeholder, window, cx));
        }
        self.sync_mcp_secret_value_placeholders(window, cx);
    }

    /// Resets the MCP add/edit form fields, secret rows, and transport placeholders back to Stdio.
    fn reset_mcp_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mcp_form_transport = McpFormTransport::Stdio;
        let Some(inputs) = &self.mcp_editor_inputs else {
            // The form was never opened. Opening it creates blank Stdio fields.
            self.mcp_secret_rows.clear();
            return;
        };
        inputs.name.update(cx, |s, cx| s.set_value("", window, cx));
        inputs.cmd.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.set_placeholder(mcp_target_placeholder(McpFormTransport::Stdio), window, cx);
        });
        inputs.args.update(cx, |s, cx| s.set_value("", window, cx));
        inputs
            .timeout
            .update(cx, |s, cx| s.set_value("", window, cx));
        inputs
            .client_id
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.mcp_secret_rows = vec![Self::make_mcp_secret_row(
            "",
            McpFormTransport::Stdio,
            false,
            self.state.mcp_secret_value_placeholder(McpBlankValue::New),
            window,
            cx,
        )];
    }

    /// Switches the active transport mode (`Stdio` vs `Http`) in the MCP add/edit form and
    /// refreshes transport-specific placeholders on existing inputs.
    pub(crate) fn set_mcp_form_transport(
        &mut self,
        transport: McpFormTransport,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mcp_form_transport = transport;
        self.sync_mcp_form_transport_placeholders(transport, window, cx);
        cx.notify();
    }

    /// Loads an existing MCP server into the Add/Edit form for editing.
    ///
    /// Stdio command and arguments are shell-quoted so Edit → Save round-trips whitespace, quotes,
    /// and Windows backslashes losslessly. Existing env var or HTTP header keys are pre-populated
    /// with blank masked value inputs so leaving them blank preserves their existing OS keychain
    /// secrets on save while removing a row deletes the secret.
    pub(crate) fn begin_edit_mcp_server(
        &mut self,
        server_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(cfg) = self
            .state
            .mcp_servers
            .iter()
            .find(|(c, _)| c.id == server_id)
            .map(|(c, _)| c.clone())
        else {
            return;
        };

        self.ensure_mcp_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let inputs = self
            .mcp_editor_inputs
            .as_ref()
            .expect("MCP editor inputs initialized");
        let name_in = inputs.name.clone();
        let cmd_in = inputs.cmd.clone();
        let args_in = inputs.args.clone();
        let timeout_in = inputs.timeout.clone();
        let client_id_in = inputs.client_id.clone();

        let new_placeholder = self.state.mcp_secret_value_placeholder(McpBlankValue::New);
        let saved_placeholder = self
            .state
            .mcp_secret_value_placeholder(McpBlankValue::KeepsSaved);
        self.editing_mcp_server_id = Some(cfg.id.clone());
        name_in.update(cx, |s, cx| s.set_value(cfg.name.clone(), window, cx));
        let timeout_str = cfg
            .tool_timeout_secs
            .map(|secs| secs.to_string())
            .unwrap_or_default();
        timeout_in.update(cx, |s, cx| s.set_value(timeout_str, window, cx));
        let client_id = self.mcp_oauth_client_id(&cfg.id);
        client_id_in.update(cx, |s, cx| s.set_value(client_id, window, cx));

        match cfg.transport {
            McpTransport::Stdio { command, args, env } => {
                self.mcp_form_transport = McpFormTransport::Stdio;
                let quoted_cmd = quote_mcp_arg(&command);
                let quoted_args = join_mcp_args(&args);
                cmd_in.update(cx, |s, cx| {
                    s.set_value(quoted_cmd, window, cx);
                    s.set_placeholder(mcp_target_placeholder(McpFormTransport::Stdio), window, cx);
                });
                args_in.update(cx, |s, cx| s.set_value(quoted_args, window, cx));
                self.mcp_secret_rows = if env.is_empty() {
                    vec![Self::make_mcp_secret_row(
                        "",
                        McpFormTransport::Stdio,
                        false,
                        new_placeholder,
                        window,
                        cx,
                    )]
                } else {
                    env.keys()
                        .map(|k| {
                            Self::make_mcp_secret_row(
                                k,
                                McpFormTransport::Stdio,
                                true,
                                saved_placeholder,
                                window,
                                cx,
                            )
                        })
                        .collect()
                };
            }
            McpTransport::Http { url, headers } => {
                self.mcp_form_transport = McpFormTransport::Http;
                cmd_in.update(cx, |s, cx| {
                    s.set_value(url, window, cx);
                    s.set_placeholder(mcp_target_placeholder(McpFormTransport::Http), window, cx);
                });
                args_in.update(cx, |s, cx| s.set_value("", window, cx));
                self.mcp_secret_rows = if headers.is_empty() {
                    vec![Self::make_mcp_secret_row(
                        "",
                        McpFormTransport::Http,
                        false,
                        new_placeholder,
                        window,
                        cx,
                    )]
                } else {
                    headers
                        .keys()
                        .map(|k| {
                            Self::make_mcp_secret_row(
                                k,
                                McpFormTransport::Http,
                                true,
                                saved_placeholder,
                                window,
                                cx,
                            )
                        })
                        .collect()
                };
            }
        }
        self.sync_mcp_secret_value_placeholders(window, cx);
        cx.notify();
    }

    /// Pre-registered OAuth client ID known for `server_id`, or an empty string.
    fn mcp_oauth_client_id(&self, server_id: &str) -> String {
        self.state
            .mcp_auth
            .iter()
            .find(|auth| auth.server_id == server_id)
            .and_then(|auth| auth.client_id.clone())
            .unwrap_or_default()
    }

    /// Cancels editing an MCP server and clears all form fields.
    pub(crate) fn cancel_edit_mcp_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_mcp_server_id = None;
        self.reset_mcp_form(window, cx);
        cx.notify();
    }

    /// Deletes an MCP server by ID, clearing the edit form if that server was being edited.
    pub(crate) fn delete_mcp_server(
        &mut self,
        server_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.mcp_servers.retain(|(c, _)| c.id != server_id);
        if self.editing_mcp_server_id.as_deref() == Some(server_id) {
            self.cancel_edit_mcp_server(window, cx);
        }
        self.emit_command(AppCommand::DeleteMcpServer {
            server_id: server_id.to_owned(),
        });
        cx.notify();
    }

    /// Asks the engine to always allow one MCP tool, for exactly the definition
    /// that the user was looking at.
    ///
    /// The UI shows the grant only once the engine reports it. The engine refuses
    /// it if the tool is gone or no longer matches `shown_definition`.
    pub(crate) fn grant_tool_always_allow(
        &mut self,
        server_id: &str,
        tool_name: &str,
        shown_definition: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        self.emit_command(AppCommand::SetToolAlwaysAllow {
            server_id: server_id.to_owned(),
            tool_name: tool_name.to_owned(),
            allowed: true,
            shown_definition: Some(shown_definition),
        });
        cx.notify();
    }

    /// Makes one tool ask before every call again.
    pub(crate) fn revoke_tool_always_allow(
        &mut self,
        server_id: &str,
        tool_name: &str,
        cx: &mut Context<Self>,
    ) {
        self.state
            .always_allow_tools
            .remove(&scoped_tool_key(server_id, tool_name));
        self.emit_command(AppCommand::SetToolAlwaysAllow {
            server_id: server_id.to_owned(),
            tool_name: tool_name.to_owned(),
            allowed: false,
            shown_definition: None,
        });
        cx.notify();
    }

    /// Revokes every `Always allow` grant of one MCP server.
    pub(crate) fn revoke_server_always_allow(&mut self, server_id: &str, cx: &mut Context<Self>) {
        self.state.always_allow_tools.retain(|key| {
            parse_scoped_tool_key(key).is_some_and(|(granted_id, _)| granted_id != server_id)
        });
        self.emit_command(AppCommand::RevokeServerAlwaysAllow {
            server_id: server_id.to_owned(),
        });
        cx.notify();
    }

    /// Adds or updates an MCP server via [`AppCommand::SaveMcpServer`], routing env/header secrets
    /// to the engine's OS keychain store and storing only a redacted copy in UI state.
    pub(crate) fn submit_add_mcp_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_mcp_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let inputs = self
            .mcp_editor_inputs
            .as_ref()
            .expect("MCP editor inputs initialized");
        let name = inputs.name.read(cx).value().trim().to_owned();
        let raw_target = inputs.cmd.read(cx).value().trim().to_owned();
        let raw_timeout = inputs.timeout.read(cx).value().trim().to_owned();
        let client_id = inputs.client_id.read(cx).value().trim().to_owned();

        if name.is_empty() || raw_target.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "MCP details required",
                "Enter both a server name and stdio command or HTTP URL.",
            );
            cx.notify();
            return;
        }

        let tool_timeout_secs = if raw_timeout.is_empty() {
            None
        } else {
            match raw_timeout.parse::<u64>() {
                Ok(secs)
                    if (MIN_MCP_TOOL_TIMEOUT_SECS..=MAX_MCP_TOOL_TIMEOUT_SECS).contains(&secs) =>
                {
                    Some(secs)
                }
                _ => {
                    self.state.push_notification(
                        NotificationLevel::Warning,
                        "Invalid MCP tool timeout",
                        format!(
                            "Tool timeout must be a whole number between {MIN_MCP_TOOL_TIMEOUT_SECS} and {MAX_MCP_TOOL_TIMEOUT_SECS} seconds, or left blank for the {DEFAULT_MCP_TOOL_TIMEOUT_SECS}s default."
                        ),
                    );
                    cx.notify();
                    return;
                }
            }
        };

        let use_http = self.mcp_form_transport == McpFormTransport::Http;
        if !use_http && (raw_target.starts_with("http://") || raw_target.starts_with("https://")) {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Switch transport to HTTP",
                "HTTP/HTTPS URLs require the HTTP transport mode. Select HTTP above and save again.",
            );
            cx.notify();
            return;
        }

        if use_http && !(raw_target.starts_with("http://") || raw_target.starts_with("https://")) {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Invalid MCP HTTP URL",
                "HTTP MCP server URLs must start with http:// or https://.",
            );
            cx.notify();
            return;
        }
        let Some(transport) = self.mcp_transport_in_form(cx) else {
            self.state.push_notification(
                NotificationLevel::Warning,
                "MCP command required",
                "Enter an executable command for this stdio MCP server.",
            );
            cx.notify();
            return;
        };

        // The form never sees saved values, so it cannot move one to another name.
        let renamed_secrets = self.renamed_mcp_secrets_without_value(cx);
        // Checked before anything is sent: the engine connects right after saving.
        let mut kept = self.edited_mcp_transport().map_or_else(Vec::new, |saved| {
            credentials_kept_for_other_server(saved, &transport)
        });
        if self.mcp_secrets_form(cx) == McpSecretsForm::EditOtherServer {
            kept.extend(renamed_secrets.iter().cloned());
        }
        if !kept.is_empty() {
            let mut query_note = "";
            if let McpTransport::Http { url, .. } = &transport
                && let Some(base) = without_saved_query(url)
            {
                // Without it, saving the old address again deletes the saved query.
                query_note = " The hidden query was removed from the URL field, so enter it again too if you go back to the old address.";
                let base = base.to_owned();
                self.new_mcp_cmd_input()
                    .update(cx, |input, cx| input.set_value(base, window, cx));
            }
            self.sync_mcp_secret_value_placeholders(window, cx);
            self.state.push_notification(
                NotificationLevel::Warning,
                "Enter the credentials again",
                format!(
                    "Nothing was saved. Credentials saved for one server are not used for another, because that would hand them to a different recipient. Enter these again if the new server needs them, or remove them: {}.{query_note} Cancel to keep the server as it was.",
                    kept.join(", ")
                ),
            );
            cx.notify();
            return;
        }
        if !renamed_secrets.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Enter the renamed secret again",
                format!(
                    "Nothing was saved. The secret stored for {} cannot be moved to another name. Enter the new name and the value again, restore the old name to keep the secret, or remove the row to delete it.",
                    renamed_secrets.join(", ")
                ),
            );
            cx.notify();
            return;
        }

        // The form shows stored credentials as placeholders. Check that they can
        // still be resolved while the user's input is intact.
        let stored = self.editing_mcp_server_id.as_deref().and_then(|id| {
            let mut servers = self.state.mcp_servers.iter();
            servers.find(|(c, _)| c.id == id).map(|(c, _)| &c.transport)
        });
        let unresolved = match (&transport, stored) {
            (McpTransport::Stdio { args, .. }, Some(McpTransport::Stdio { args: old, .. })) => {
                first_unresolved_arg(old, args).is_some()
            }
            (McpTransport::Stdio { args, .. }, _) => first_unresolved_arg(&[], args).is_some(),
            (McpTransport::Http { url, .. }, stored) => {
                let base = |url: &str| url.split(['?', '#']).next().unwrap_or("").to_owned();
                url_path_is_masked(url)
                    && !matches!(stored, Some(McpTransport::Http { url: old, .. }) if base(old) == base(url))
            }
        };
        if unresolved {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Re-enter MCP credential",
                "The flag or text around a [REDACTED] placeholder was changed, so the stored credential no longer applies. Replace the placeholder with the credential and save again.",
            );
            cx.notify();
            return;
        }

        let mut keys_without_value: Vec<String> = Vec::new();
        let (id, enabled) = if let Some(edit_id) = self.editing_mcp_server_id.take() {
            let existing = self
                .state
                .mcp_servers
                .iter()
                .find(|(c, _)| c.id == edit_id)
                .map(|(c, _)| c);
            // Environment variables and headers are stored separately, so the store
            // keeps no value across a change of the transport.
            if let Some(prev) = existing
                && std::mem::discriminant(&prev.transport) != std::mem::discriminant(&transport)
            {
                keys_without_value = mcp_transport_secrets(&transport)
                    .iter()
                    .filter(|(_, value)| value.is_empty())
                    .map(|(key, _)| key.clone())
                    .collect();
            }
            let existing_enabled = existing.is_none_or(|c| c.enabled);
            (edit_id, existing_enabled)
        } else {
            (slugify_mcp_server_id(&name, &self.state.mcp_servers), true)
        };

        let config = McpServerConfig {
            id: id.clone(),
            name: name.clone(),
            transport,
            enabled,
            tool_timeout_secs,
        };
        let mut redacted = config.redacted_for_ui();
        if let McpTransport::Stdio { args, .. } = &mut redacted.transport {
            // The store numbers them by position too. Editing the server again
            // before its snapshot arrives must not name another argument.
            *args = renumber_arg_placeholders(args);
        }

        self.reset_mcp_form(window, cx);

        if let Some((existing_cfg, _)) = self.state.mcp_servers.iter_mut().find(|(c, _)| c.id == id)
        {
            *existing_cfg = redacted;
        } else {
            self.state
                .mcp_servers
                .push((redacted, shale_core::McpServerStatus::Disconnected));
        }

        self.emit_command(AppCommand::SaveMcpServer { config });
        if use_http && client_id != self.mcp_oauth_client_id(&id) {
            self.emit_command(AppCommand::SetMcpOAuthClientId {
                server_id: id,
                client_id: (!client_id.is_empty()).then_some(client_id),
            });
        }
        if !keys_without_value.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "MCP server transport changed",
                format!(
                    "Secrets saved for the previous transport of \"{name}\" are not carried over. Edit the server and enter a value for: {}.",
                    keys_without_value.join(", ")
                ),
            );
        }
        // The engine reports success once the keychain has accepted the secrets, and
        // whether they are kept for this session only.
        cx.notify();
    }

    /// Emits [`AppCommand::ImportDefaultExternalConfig`]; the engine resolves the app's
    /// platform-standard config path, which depends on the process environment.
    pub(crate) fn import_mcp_from_external_app(
        &mut self,
        app: ExternalAppKind,
        cx: &mut Context<Self>,
    ) {
        self.emit_command(AppCommand::ImportDefaultExternalConfig { app });
        cx.notify();
    }

    /// Pauses all enabled MCP servers, or brings back those that were paused.
    ///
    /// With nothing to bring back it opens the list of servers: enabling one is the
    /// user's decision, because a local server runs as a program with their rights.
    pub(crate) fn toggle_composer_mcp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paused = match self.state.composer_mcp_status() {
            ComposerMcpStatus::On { .. } => true,
            ComposerMcpStatus::Paused { .. } => false,
            ComposerMcpStatus::NoneEnabled => {
                self.state.settings_tab = SettingsTab::Mcp;
                self.set_mode(AppMode::Settings, window, cx);
                return;
            }
        };
        // Show the expected result now. The engine reports the real one.
        if paused {
            self.state.mcp_paused_servers.clear();
            for (config, _) in &mut self.state.mcp_servers {
                if std::mem::take(&mut config.enabled) {
                    self.state.mcp_paused_servers.push(config.id.clone());
                }
            }
        } else {
            let resumed = std::mem::take(&mut self.state.mcp_paused_servers);
            for (config, _) in &mut self.state.mcp_servers {
                config.enabled |= resumed.contains(&config.id);
            }
        }
        self.emit_command(AppCommand::SetMcpServersPaused { paused });
        cx.notify();
    }

    /// Toggles the 2-column Keyboard Cheat-Sheet modal (`Cmd/Ctrl-/`).
    pub fn toggle_keyboard_cheatsheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.keyboard_cheatsheet_open {
            self.close_keyboard_cheatsheet(window, cx);
        } else {
            self.open_keyboard_cheatsheet(window, cx);
        }
    }

    /// Opens the Keyboard Cheat-Sheet and moves focus into it.
    pub(crate) fn open_keyboard_cheatsheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.capture_dialog_overlay_origin(window, cx);
        self.close_command_palette(window, cx);
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        self.state.notification_history_open = false;
        self.close_quick_ask_state(cx);
        self.state.keyboard_cheatsheet_open = true;
        // The sheet has no focusable control, so focus its card: that activates the Tab trap.
        self.dialog_overlay_focus.focus(window, cx);
        cx.notify();
    }

    /// Closes the Keyboard Cheat-Sheet and returns focus to the control that opened it.
    pub(crate) fn close_keyboard_cheatsheet(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.keyboard_cheatsheet_open = false;
        self.restore_dialog_overlay_origin(window, cx);
        cx.notify();
    }

    /// Builds the built-in values that `template` uses. The clipboard is read only when the
    /// template contains `{{clipboard}}`.
    ///
    /// `selection` never has a value here, so the variable strip asks for it.
    pub(crate) fn build_prompt_builtin_context(
        &self,
        template: &PromptTemplate,
        cx: &gpui_kit::App,
    ) -> PromptBuiltinContext {
        let clipboard = uses_clipboard(template)
            .then(|| cx.read_from_clipboard())
            .flatten()
            .and_then(|item| item.text())
            .filter(|s| !s.is_empty());
        PromptBuiltinContext {
            clipboard,
            ..self.prompt_builtins_without_clipboard()
        }
    }

    fn prompt_builtins_without_clipboard(&self) -> PromptBuiltinContext {
        let model = (!self.state.active_model_id.trim().is_empty())
            .then(|| self.state.active_model_id.clone());
        PromptBuiltinContext {
            clipboard: None,
            date: Some(self.state.format_prompt_date(chrono::Utc::now())),
            model,
            selection: None,
        }
    }

    /// Moves selection inside the inline Composer `/` slash command menu.
    pub(crate) fn move_slash_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let val = self.composer_input.read(cx).value();
        let len = self.state.filtered_slash_menu_items(&val).len();
        if len == 0 {
            self.state.slash_menu_open = false;
            self.state.slash_menu_selected = 0;
            return;
        }
        self.state.slash_menu_selected = if self.state.slash_menu_enter_applies(&val) {
            let cur = self.state.slash_menu_selected.min(len - 1) as isize;
            (cur + delta).rem_euclid(len as isize) as usize
        } else if delta > 0 {
            // Nothing is highlighted yet, so the first press highlights an end of the list.
            0
        } else {
            len - 1
        };
        self.state.slash_menu_navigated = true;
        cx.notify();
    }

    /// Puts a filled-in template into the composer for the user to review and send.
    fn insert_expanded_prompt(
        &mut self,
        command: &str,
        rendered: RenderedPrompt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !rendered.is_complete() {
            let missing = rendered
                .unresolved_variables
                .iter()
                .map(|name| format!("{{{{{name}}}}}"))
                .collect::<Vec<_>>()
                .join(", ");
            self.state.push_notification(
                NotificationLevel::Warning,
                "Template has empty fields",
                format!("{command} still contains {missing}. Replace it before you send."),
            );
        }
        self.plain_text_draft = Some(rendered.text.trim().to_owned());
        // Holding the key must not send the prompt before the user could read it.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        self.replace_composer_text_undoably(rendered.text, window, cx);
        self.composer_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Marks the current draft as plain text: sending it does not run a template, even when its
    /// first word is a template command. Any later change to the text ends this.
    pub(crate) fn keep_draft_as_text(&mut self, cx: &mut Context<Self>) {
        self.plain_text_draft = Some(self.composer_input.read(cx).value().trim().to_owned());
        cx.notify();
    }

    /// Describes what sending `draft` does when its first word runs a template, or returns `None`
    /// when `draft` is sent as typed or the command picker already shows the choice.
    pub(crate) fn template_draft_hint(&self, draft: &str) -> Option<String> {
        let draft = draft.trim();
        if self.state.slash_menu_open || self.plain_text_draft.as_deref() == Some(draft) {
            return None;
        }
        let (command, argument) = parse_slash_invocation(draft)?;
        let template = self.state.prompt_library.get(&command)?;
        // Assumes that there is clipboard text: reading it on every frame would be slow.
        let builtins = PromptBuiltinContext {
            clipboard: Some(String::new()),
            ..self.prompt_builtins_without_clipboard()
        };
        let asked = template.variables_to_ask(&builtins);
        let field = typed_text_field(template, &asked).filter(|_| !argument.is_empty());
        if field.is_none() && !argument.is_empty() {
            return Some(format!(
                "{command} has no field for your text. Esc keeps your line as text."
            ));
        }
        let mut verb = "opens";
        let mut details = String::new();
        if let Some(field) = field {
            let mut others = asked.iter().filter(|v| v.name != field.name);
            if field.default_value.is_none()
                && others.all(|v| v.default_value.is_some())
                && !uses_clipboard(template)
            {
                verb = "sends";
            }
            // Includes built-ins that have no value, such as `{{selection|none}}`.
            let defaults = template.variables().into_iter().filter_map(|v| {
                if v.name == field.name || (v.is_builtin && builtins.get(&v.name).is_some()) {
                    return None;
                }
                let default = v.default_value.as_deref()?;
                Some(format!(", {}: {}", v.name, shorten_for_hint(default)))
            });
            details = format!(
                " ({}: your text{})",
                field.name,
                defaults.collect::<String>()
            );
        }
        let send_key = self.send_key_label();
        Some(format!(
            "{send_key} {verb} {command}{details}. Esc keeps your line as text."
        ))
    }

    /// Returns the key that sends the composer in the current send mode.
    pub(crate) fn send_key_label(&self) -> &'static str {
        match self.state.send_mode {
            SendMode::EnterSends => "Enter",
            SendMode::ModEnterSends => platform_shortcut("⌘↵", "Ctrl+Enter"),
        }
    }

    /// Counts one use of the template behind `command`.
    fn record_prompt_use(&mut self, command: String) {
        self.state.prompt_library.record_use(&command);
        self.emit_command(AppCommand::RecordPromptTemplateUse { command });
    }

    /// Runs a template that got no text: inserts it, or opens the strip when it has fields.
    /// `typed_line` is what the user typed to run it.
    fn run_prompt_template(
        &mut self,
        template: PromptTemplate,
        typed_line: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let builtins = self.build_prompt_builtin_context(&template, cx);
        if template.variables_to_ask(&builtins).is_empty() {
            self.record_prompt_use(template.command.clone());
            let rendered = template.render_with_context(&BTreeMap::new(), &builtins);
            self.insert_expanded_prompt(&template.command, rendered, window, cx);
        } else {
            self.open_prompt_var_fill(template, builtins, &BTreeMap::new(), typed_line, window, cx);
        }
    }

    /// Decides what sending `content` does when it may be a `/command text` line.
    ///
    /// The text fills the first field without a default, and the prompt is sent if that was the
    /// only one. Otherwise the strip opens so the user can check or complete the fields. It also
    /// opens when the template uses the clipboard, whose text the user has not seen yet. That does
    /// not depend on what was copied, so that [`Self::template_draft_hint`] is always right.
    fn resolve_slash_submission(
        &mut self,
        content: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SlashSubmission {
        if self.plain_text_draft.as_deref() == Some(content) {
            return SlashSubmission::AsTyped;
        }
        let Some((command, argument)) = parse_slash_invocation(content) else {
            return SlashSubmission::AsTyped;
        };
        let Some(template) = self.state.prompt_library.get(&command).cloned() else {
            return SlashSubmission::AsTyped;
        };
        self.state.slash_menu_open = false;
        if argument.is_empty() {
            self.run_prompt_template(template, content.to_owned(), window, cx);
            return SlashSubmission::Handled;
        }

        let mut builtins = self.build_prompt_builtin_context(&template, cx);
        // As a value instead of a built-in, the clipboard text gets a field of its own.
        let copied = builtins.clipboard.replace(String::new());
        let asked = template.variables_to_ask(&builtins);
        builtins.clipboard = None;
        let Some(field) = typed_text_field(&template, &asked) else {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Message not sent",
                format!("{command} has no field for the text after it. Send {command} alone, or add a {{{{field}}}} to the template."),
            );
            cx.notify();
            return SlashSubmission::Handled;
        };
        let mut values = BTreeMap::from([(field.name.clone(), argument.to_owned())]);
        let clipboard = template
            .variables()
            .into_iter()
            .find(|v| v.name == "clipboard");
        let uses_clipboard = clipboard.is_some();
        if let Some(text) = clipboard.and_then(|v| copied.or(v.default_value)) {
            values.entry("clipboard".to_owned()).or_insert(text);
        }
        let rendered = template.render_with_context(&values, &builtins);
        if field.default_value.is_none() && !uses_clipboard && rendered.is_complete() {
            return SlashSubmission::Expanded {
                command,
                text: rendered.text.trim().to_owned(),
            };
        }
        self.open_prompt_var_fill(template, builtins, &values, content.to_owned(), window, cx);
        SlashSubmission::Handled
    }

    /// Opens the inline template variable fill strip inside the Composer card, with `values`
    /// already filled in, and counts one use of the template.
    ///
    /// Does nothing but tell the user when another template still holds text they typed.
    fn open_prompt_var_fill(
        &mut self,
        template: PromptTemplate,
        builtins: PromptBuiltinContext,
        values: &BTreeMap<String, String>,
        typed_line: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(open_command) = self.edited_prompt_var_command(cx) {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Another template is open",
                format!(
                    "Insert or cancel {open_command} before you open {}.",
                    template.command
                ),
            );
            cx.notify();
            return;
        }
        self.record_prompt_use(template.command.clone());
        let mut variables = template.variables();
        let asked = template.variables_to_ask(&builtins);
        variables.retain(|v| values.contains_key(&v.name) || asked.contains(v));
        let mut inputs = Vec::with_capacity(variables.len());
        for var in &variables {
            let placeholder = match &var.default_value {
                Some(def) if !def.is_empty() => format!("{} (default: {def})", var.name),
                _ => var.name.clone(),
            };
            let initial_value = values
                .get(&var.name)
                .or(var.default_value.as_ref())
                .cloned()
                .unwrap_or_default();
            // Multi-line, because a single-line input drops the line breaks of pasted code.
            let input = cx.new(|cx| {
                let mut s = TextareaState::new(window, cx)
                    .placeholder(placeholder)
                    .auto_grow(1, composer::PROMPT_VAR_FIELD_MAX_ROWS)
                    .soft_wrap(true);
                if !initial_value.is_empty() {
                    s = s.default_value(initial_value);
                }
                s
            });
            inputs.push(input);
        }

        // Skip a field that `/command text` already filled.
        let first_to_fill = variables
            .iter()
            .position(|v| !values.contains_key(&v.name))
            .unwrap_or(0);
        if let Some(input) = inputs.get(first_to_fill) {
            input.update(cx, |s, cx| s.focus(window, cx));
        }

        self.replace_composer_text_undoably(String::new(), window, cx);
        // Holding the key must not insert the fields before the user could check them.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        let fields = variables
            .into_iter()
            .map(|var| FillField {
                name: var.name,
                required: false,
                default_value: var.default_value,
            })
            .collect();
        let mut form = ActivePromptVarFill::new(FillSource::Template(template), fields, inputs);
        form.builtins = builtins;
        form.typed_line = typed_line;
        self.active_prompt_vars = Some(form);
        cx.notify();
    }

    /// Returns the command of the open template when one of its fields holds text that is not
    /// just the field's default.
    fn edited_prompt_var_command(&self, cx: &gpui_kit::App) -> Option<String> {
        let active = self.active_prompt_vars.as_ref()?;
        let edited = active
            .fields
            .iter()
            .zip(&active.inputs)
            .any(|(field, input)| {
                let value = input.read(cx).value();
                !value.is_empty() && field.default_value.as_deref() != Some(value.as_ref())
            });
        edited.then(|| active.source.label().to_owned())
    }

    /// Moves focus between inline template variable inputs (`Tab` / `Shift+Tab`).
    pub(crate) fn cycle_prompt_var_focus(
        &mut self,
        reverse: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ref active) = self.active_prompt_vars else {
            return;
        };
        let len = active.inputs.len();
        if len == 0 {
            return;
        }
        let current = active
            .inputs
            .iter()
            .position(|input| input.read(cx).focus_handle(cx).is_focused(window));
        let next = match current {
            Some(idx) if reverse => (idx + len - 1) % len,
            Some(idx) => (idx + 1) % len,
            None => 0,
        };
        if let Some(target) = active.inputs.get(next) {
            target.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    /// Expands the active template with filled variable values + built-ins into `composer_input`,
    /// above any text typed there while the strip was open.
    pub(crate) fn commit_prompt_var_fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut active) = self.active_prompt_vars.take() else {
            return;
        };
        // The model may have changed while the strip was open, for example with the chat.
        let current_model = self.prompt_builtins_without_clipboard().model;
        if active.builtins.model.is_some() && current_model.is_some() {
            active.builtins.model = current_model;
        }
        let FillSource::Template(ref template) = active.source else {
            self.commit_mcp_fill(active, window, cx);
            return;
        };
        let mut rendered = template.render_with_context(&active.values(cx), &active.builtins);
        let draft = self.composer_input.read(cx).value();
        if !draft.trim().is_empty() {
            rendered.text = format!("{}\n\n{draft}", rendered.text.trim_end());
        }
        self.insert_expanded_prompt(&template.command, rendered, window, cx);
    }

    /// Cancels the inline template variable fill strip and refocuses `composer_input`, putting
    /// back the `/command text` line that opened it. Text typed into the composer meanwhile stays
    /// below that line. A command alone is not worth putting in front of it.
    pub(crate) fn cancel_prompt_var_fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed_line = self
            .active_prompt_vars
            .take()
            .map(|active| active.typed_line)
            .unwrap_or_default();
        let draft = self.composer_input.read(cx).value();
        let restored = if draft.trim().is_empty() {
            (!typed_line.is_empty()).then_some(typed_line)
        } else {
            typed_line
                .trim()
                .contains(char::is_whitespace)
                .then(|| format!("{typed_line}\n\n{draft}"))
        };
        if let Some(text) = restored {
            self.replace_composer_text_undoably(text, window, cx);
        }
        self.composer_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Returns `true` when any modal overlay is currently open above the main workspace.
    pub(crate) fn has_modal_overlay_open(&self) -> bool {
        self.state.quick_ask_open
            || self.is_dialog_overlay_open()
            || self.state.pending_delete.is_some()
    }

    /// Returns `true` when the Command Palette, model picker, Global Search, or Keyboard
    /// Cheat-Sheet is open. Quick Ask keeps its own focus bookkeeping.
    pub(crate) fn is_dialog_overlay_open(&self) -> bool {
        self.state.command_palette_open
            || self.state.global_search_open
            || self.state.model_picker_target.is_some()
            || self.state.keyboard_cheatsheet_open
            || self.state.folder_ui.editor.is_some()
            || self.state.notification_history_open
    }

    /// Remembers the focused control so closing the overlay about to open can return to it.
    ///
    /// Call this before closing any overlay that is being replaced. When one overlay replaces
    /// another (for example the palette opening Global Search), the first origin is kept: the
    /// replaced overlay's input is about to disappear.
    pub(crate) fn capture_dialog_overlay_origin(&mut self, window: &Window, cx: &gpui_kit::App) {
        if self.is_dialog_overlay_open() || self.dialog_overlay_focus.contains_focused(window, cx) {
            return;
        }
        self.dialog_overlay_origin = window.focused(cx).map(|handle| (self.state.mode, handle));
    }

    /// Returns focus to the control that opened the dialog overlay.
    ///
    /// Falls back to Quick Ask when it is still open underneath, otherwise to the root view, when
    /// there was no such control or the workspace mode it belonged to is no longer shown.
    pub(crate) fn restore_dialog_overlay_origin(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Enter may have closed the overlay and still be held. Its repeats must not press the
        // control that gets the focus back, for example Send or Approve.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        match self.dialog_overlay_origin.take() {
            Some((mode, origin)) if mode == self.state.mode => origin.focus(window, cx),
            _ if self.state.quick_ask_open => {
                let input = self.ensure_quick_ask_input(window, cx);
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            _ => self.focus_handle.focus(window, cx),
        }
    }

    /// Returns `true` when keyboard focus is inside one of the active inline prompt-variable inputs.
    pub(crate) fn is_prompt_var_input_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.active_prompt_vars.as_ref().is_some_and(|active| {
            active
                .inputs
                .iter()
                .any(|input| input.read(cx).focus_handle(cx).is_focused(window))
        })
    }

    /// Applies the currently highlighted inline `/` slash command or prompt template.
    pub(crate) fn apply_selected_slash_command(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let val = self.composer_input.read(cx).value();
        let items = self.state.filtered_slash_menu_items(&val);
        if items.is_empty() {
            self.state.slash_menu_open = false;
            return;
        }
        let idx = self.state.slash_menu_selected.min(items.len() - 1);
        let item = items[idx].clone();
        self.state.slash_menu_open = false;
        self.state.slash_menu_selected = 0;
        // A held key would go on to send an attachment, or the draft that a command brings back.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);

        match item {
            SlashMenuItem::Action(cmd) => {
                self.replace_composer_text_undoably(String::new(), window, cx);
                match cmd.name {
                    "/fork" => {
                        if let Some(tree) = self.state.active_tree.as_ref() {
                            let conv = tree.conversation();
                            if let Some(leaf_id) = conv.active_leaf {
                                self.emit_command(AppCommand::ForkConversation {
                                    conversation_id: conv.id,
                                    pivot_message_id: leaf_id,
                                    new_title: None,
                                });
                            } else {
                                self.state.push_notification(
                                    NotificationLevel::Warning,
                                    "Nothing to fork",
                                    "Send at least one message before forking.",
                                );
                            }
                        } else {
                            self.state.push_notification(
                                NotificationLevel::Warning,
                                "No active conversation",
                                "Open or start a conversation before running /fork.",
                            );
                        }
                    }
                    "/arena" => self.set_mode(AppMode::Arena, window, cx),
                    // Takes an argument, so leave the command in the composer.
                    "/image" => self.composer_input.update(cx, |s, cx| {
                        s.set_value("/image ", window, cx);
                        s.focus(window, cx);
                    }),
                    "/system" => self.toggle_system_prompt_editor(window, cx),
                    "/export" => {
                        self.state.settings_tab = SettingsTab::Data;
                        self.set_mode(AppMode::Settings, window, cx);
                    }
                    "/theme" => self.cycle_builtin_theme(cx),
                    "/clear" => self.create_new_chat(window, cx),
                    _ => {}
                }
            }
            SlashMenuItem::McpPrompt(item) => self.begin_mcp_prompt(item.prompt, window, cx),
            SlashMenuItem::Prompt(tpl) => {
                self.run_prompt_template(tpl, val.to_string(), window, cx);
            }
        }
        cx.notify();
    }

    /// Re-evaluates the active `@` context mention trigger at `cursor_byte` in the composer draft.
    pub(crate) fn sync_mention_trigger(
        &mut self,
        draft: &str,
        cursor_byte: usize,
        _cx: &mut Context<Self>,
    ) {
        let Some(trigger) = parse_mention_trigger(draft, cursor_byte) else {
            self.state.mention_menu_open = false;
            self.state.mention_trigger = None;
            self.state.mention_selected = 0;
            self.state.knowledge_preview_hits.clear();
            return;
        };

        let category_changed = self
            .state
            .mention_trigger
            .as_ref()
            .is_none_or(|prev| prev.category != trigger.category);
        let filter_changed = self
            .state
            .mention_trigger
            .as_ref()
            .is_none_or(|prev| prev.filter != trigger.filter);

        self.state.mention_trigger = Some(trigger.clone());

        if trigger.category == Some(MentionCategory::Knowledge) {
            let trimmed = trigger.filter.trim();
            if trimmed.len() < 2 {
                self.state.knowledge_preview_hits.clear();
            } else if filter_changed || category_changed {
                // An empty list means the default folders, so name them only when
                // this conversation has its own selection.
                let has_overrides = self.state.current_knowledge_overrides().is_some();
                let folder_ids: Vec<String> = if has_overrides {
                    self.state
                        .active_knowledge_folders()
                        .map(|f| f.id.clone())
                        .collect()
                } else {
                    Vec::new()
                };
                if has_overrides && folder_ids.is_empty() {
                    self.state.knowledge_preview_hits.clear();
                } else {
                    self.emit_command(AppCommand::SearchKnowledgePreview {
                        query: trimmed.to_owned(),
                        folder_ids,
                        limit: 8,
                    });
                }
            }
        } else if trigger.category == Some(MentionCategory::File)
            && (category_changed || self.state.indexed_files.is_empty())
            && !self.state.knowledge_folders.is_empty()
        {
            self.emit_command(AppCommand::ListIndexedFiles {
                query: trigger.filter.trim().to_owned(),
                limit: 50,
            });
        }

        let entries_len = self.state.mention_entries().len();
        self.state.mention_menu_open = true;
        if category_changed || self.state.mention_selected >= entries_len {
            self.state.mention_selected = 0;
        }
    }

    /// Moves selection inside the inline Composer `@` context mention popover.
    pub(crate) fn move_mention_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.state.mention_entries().len();
        if len == 0 {
            self.state.mention_menu_open = false;
            self.state.mention_selected = 0;
            return;
        }
        let cur = self.state.mention_selected.min(len - 1) as isize;
        self.state.mention_selected = (cur + delta).rem_euclid(len as isize) as usize;
        cx.notify();
    }

    /// Accepts the currently highlighted `@` context mention entry.
    pub(crate) fn apply_selected_mention(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.state.mention_entries();
        if entries.is_empty() {
            self.state.mention_menu_open = false;
            self.state.mention_trigger = None;
            return;
        }
        let idx = self.state.mention_selected.min(entries.len() - 1);
        let entry = entries[idx].clone();
        let val = self.composer_input.read(cx).value().to_string();
        let trigger = self.state.mention_trigger.clone();
        // Holding the key must not send the message that it just changed.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);

        match entry {
            MentionEntry::SelectCategory(cat) => {
                if let Some(trig) = trigger {
                    let before = val.get(..trig.start_byte).unwrap_or("");
                    let after = val.get(trig.end_byte..).unwrap_or("");
                    let inserted = format!("{} ", cat.as_prefix());
                    let next_cursor_byte = before.len() + inserted.len();
                    let next = format!("{before}{inserted}{after}");
                    let pos = byte_offset_to_position(&next, next_cursor_byte);
                    self.composer_input.update(cx, |s, cx| {
                        s.set_value(next.clone(), window, cx);
                        s.set_cursor_position(pos, window, cx);
                    });
                    self.schedule_composer_draft_save(cx);
                    self.sync_mention_trigger(&next, next_cursor_byte, cx);
                }
                cx.notify();
            }
            MentionEntry::AttachIndexedFile(file) => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.emit_command(AppCommand::AttachFiles {
                    target: self.composer_target(),
                    paths: vec![file.absolute_path],
                });
                cx.notify();
            }
            MentionEntry::BrowseFile => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.prompt_attach_files(window, cx);
                cx.notify();
            }
            MentionEntry::AttachKnowledgeFolder { folder_id, .. } => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.set_knowledge_folder_active(&folder_id, true, cx);
                // Knowledge RAG is one setting for every chat, so choosing a folder
                // for this chat must not switch it back on.
                if !self.state.knowledge_rag_enabled {
                    self.state.push_notification(
                        NotificationLevel::Warning,
                        "Knowledge RAG Is Off",
                        "This folder is not searched until you turn on Knowledge RAG, which applies to every chat.",
                    );
                    self.ensure_toast_timer(cx);
                }
            }
            MentionEntry::AddLocalFolder => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.prompt_add_knowledge_folder(window, cx);
                cx.notify();
            }
            MentionEntry::AttachKnowledgePassage(hit) => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                let label = format!("{}:{}-{}", hit.relative_path, hit.start_line, hit.end_line);
                let body = format!("[{label}]\n{}", hit.excerpt);
                let size_bytes = body.len() as u64;
                self.state.attach_to_composer(Attachment {
                    id: AttachmentId::new(),
                    name: label,
                    mime_type: "text/plain".into(),
                    kind: AttachmentKind::TextSnippet,
                    size_bytes,
                    path: Some(hit.relative_path),
                    data_base64: Some(encode_base64(body.as_bytes())),
                });
                cx.notify();
            }
            MentionEntry::FetchUrl(url) => {
                if url.trim().is_empty() {
                    return;
                }
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                if !self.state.pending_url_fetches.contains(&url) {
                    self.state.pending_url_fetches.push(url.clone());
                }
                self.emit_command(AppCommand::FetchUrlContext {
                    window_id: self.state.window_id,
                    url,
                });
                cx.notify();
            }
            MentionEntry::AttachMcpResource(resource) => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.request_mcp_resource(resource.server_id, resource.uri);
                cx.notify();
            }
            MentionEntry::FillMcpResourceTemplate(template) => {
                self.strip_active_mention_from_composer(&val, trigger.as_ref(), window, cx);
                self.begin_mcp_resource_template(template, window, cx);
                cx.notify();
            }
        }
    }

    fn strip_active_mention_from_composer(
        &mut self,
        current_val: &str,
        trigger: Option<&shale_core::MentionTrigger>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.mention_menu_open = false;
        self.state.mention_trigger = None;
        self.state.mention_selected = 0;
        self.state.knowledge_preview_hits.clear();
        if let Some(trig) = trigger {
            let (stripped, new_cursor_byte) = strip_mention_trigger(current_val, trig);
            let pos = byte_offset_to_position(&stripped, new_cursor_byte);
            self.composer_input.update(cx, |s, cx| {
                s.set_value(stripped, window, cx);
                s.set_cursor_position(pos, window, cx);
            });
            self.schedule_composer_draft_save(cx);
        }
    }

    /// Opens the native OS file picker to attach one or more local files to the composer.
    pub(crate) fn prompt_attach_files(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        // The user may open another chat before choosing a file.
        let target = self.composer_target();
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach files to message".into()),
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && !paths.is_empty()
            {
                let _ = weak.update(cx, |this, cx| {
                    this.attach_paths(target, paths, cx);
                });
            }
        })
        .detach();
    }

    /// Opens the native OS file picker to choose a database backup. Settings then asks for
    /// confirmation before anything happens.
    pub(crate) fn prompt_database_restore(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a Shale backup".into()),
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(first) = paths.into_iter().next()
            {
                let path = first.to_string_lossy().into_owned();
                let _ = weak.update(cx, |this, cx| {
                    this.state.database_restore_candidate = Some(path);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Opens the native OS folder picker to register and index a local knowledge folder.
    pub(crate) fn prompt_add_knowledge_folder(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add local knowledge folder".into()),
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(first) = paths.into_iter().next()
            {
                let path_str = first.to_string_lossy().into_owned();
                let _ = weak.update(cx, |this, cx| {
                    this.emit_command(AppCommand::AddKnowledgeFolder { path: path_str });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Opens the native OS file picker and fills `input` with the chosen file's path.
    ///
    /// Choosing a file does not start the import, so the path can still be reviewed or edited.
    pub(crate) fn browse_import_file(
        &mut self,
        input: Entity<InputState>,
        prompt: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn_in(window, async move |weak, cx| {
            // A dropped sender means that the dialog went away without an answer.
            let Ok(selection) = rx.await else { return };
            let selection = selection.map(|paths| paths.and_then(|p| p.into_iter().next()));
            let _ = weak.update_in(cx, |this, window, cx| {
                // The field holds text, so such a path would name a file that does not exist.
                if let Ok(Some(path)) = &selection
                    && path.to_str().is_none()
                {
                    this.state.push_notification(
                        NotificationLevel::Error,
                        "Cannot import this file",
                        "Its name or folder contains characters that are not valid text. Rename it, then browse again.",
                    );
                    cx.notify();
                    return;
                }
                this.apply_picked_path(&input, selection, window, cx);
            });
        })
        .detach();
    }

    /// Opens the native OS save panel and fills the custom export path with the chosen destination.
    ///
    /// The panel starts in the Downloads folder with `suggested_name` as the file name.
    pub(crate) fn browse_export_destination(
        &mut self,
        suggested_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conversation_id) = self.state.active_conversation_id() else {
            return;
        };
        // Only builds a path. If the folder does not exist, the OS dialog picks its own start.
        let directory = home_dir_from_env()
            .map(|home| home.join("Downloads"))
            .unwrap_or_default();
        let suggested_name = if cfg!(target_os = "macos") {
            name_kept_by_save_panel(suggested_name)
        } else {
            suggested_name.to_owned()
        };
        let rx = cx.prompt_for_new_path(&directory, Some(&suggested_name));
        let input = self.ensure_export_path_input(window, cx);
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(selection) = rx.await else { return };
            let _ = weak.update_in(cx, |this, window, cx| {
                let picked = selection.as_ref().ok().cloned().flatten();
                // The panel does not block the app, so the active thread can change while it is
                // open. The choice was made for the previous thread and must not reach this one.
                if picked.is_some() && this.state.active_conversation_id() != Some(conversation_id) {
                    this.state.push_notification(
                        NotificationLevel::Info,
                        "Export destination not used",
                        "The active thread changed while the save dialog was open. Browse again to export this thread.",
                    );
                    cx.notify();
                    return;
                }
                // The folders of a portal path are not the real ones, so show only the name.
                let shown = selection.map(|path| {
                    path.map(|path| match path.file_name() {
                        Some(name) if is_portal_document(&path) => name.into(),
                        _ => path,
                    })
                });
                this.apply_picked_path(&input, shown, window, cx);
                if let Some(path) = picked {
                    this.last_save_request += 1;
                    let request_id = this.last_save_request;
                    // The panel may have asked about another name than this one. Then there is
                    // no permission to replace anything, and Shale asks itself.
                    if !(cfg!(target_os = "macos") && save_panel_may_have_shortened(&path)) {
                        this.emit_command(AppCommand::CheckSaveDestination {
                            window_id: this.state.window_id,
                            request_id,
                            destination: path.clone(),
                        });
                    }
                    this.picked_export = Some(PickedExport {
                        conversation_id,
                        request_id,
                        permission: SavePermission::CreateOnly,
                        path,
                        shown: input.read(cx).value().to_string(),
                    });
                    // A new choice is a new request, not a repeat of the previous export.
                    this.last_export_click = None;
                }
            });
        })
        .detach();
    }

    /// Clears a save panel destination that was chosen for a conversation that is no longer active.
    fn expire_picked_export_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .picked_export
            .as_ref()
            .is_some_and(|p| Some(p.conversation_id) != self.state.active_conversation_id())
        {
            self.picked_export = None;
            self.ensure_export_path_input(window, cx)
                .update(cx, |s, cx| s.set_value("", window, cx));
        }
    }

    /// Exports `conversation_id` to the custom path, or to `default_name` when that is blank.
    ///
    /// A destination from the save panel is used once and then cleared, even if it was edited, so
    /// that a later export cannot silently replace the file. A path the user typed stays.
    ///
    /// Repeated clicks are ignored. The first click clears a picked destination, so the second
    /// one would write the default name, which the user never chose and which may already exist.
    pub(crate) fn export_conversation(
        &mut self,
        conversation_id: ConversationId,
        format: shale_core::ExportFormat,
        default_name: &str,
        click: &gpui_kit::ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = cx.background_executor().now();
        let input = self.ensure_export_path_input(window, cx);
        let text = input.read(cx).value().to_string();
        // Ignored clicks count too, so a held key or a run of clicks stays one request.
        let previous = self.last_export_click.replace(ExportClick {
            conversation_id,
            format,
            at: now,
            text_after: text.clone(),
        });
        let repeated = previous.is_some_and(|p| {
            p.conversation_id == conversation_id
                && p.format == format
                // Another path in the field is a new request, however soon it comes.
                && p.text_after == text
                && now.saturating_duration_since(p.at) < EXPORT_REPEAT_INTERVAL
        });
        // The system's double-click interval can be longer than ours.
        if repeated || click.click_count() > 1 {
            return;
        }

        let picked = self.picked_export.take();
        if picked.is_some() {
            input.update(cx, |s, cx| s.set_value("", window, cx));
            if let Some(click) = &mut self.last_export_click {
                click.text_after.clear();
            }
        }
        let picked_for_other = picked
            .as_ref()
            .is_some_and(|p| p.conversation_id != conversation_id);
        if let Some(picked) = picked
            && !picked_for_other
            && picked.shown == text
        {
            self.emit_command(AppCommand::ExportConversationToConfirmedPath {
                window_id: self.state.window_id,
                conversation_id,
                format,
                destination: picked.path,
                permission: picked.permission,
            });
            cx.notify();
            return;
        }
        let custom = text.trim();
        let destination_path = if custom.is_empty() || picked_for_other {
            default_name.to_owned()
        } else {
            custom.to_owned()
        };
        self.emit_command(AppCommand::ExportConversation {
            conversation_id,
            format,
            destination_path,
        });
        cx.notify();
    }

    /// Asks the first of `export_questions`, exports again if the user agrees, and then asks the
    /// next one.
    fn ask_before_replacing_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(question) = self.export_questions.front() else {
            return;
        };
        let destination = &question.destination;
        let name = destination.file_name().unwrap_or_default();
        let folder = destination.parent().unwrap_or(destination);
        // The order matters on macOS. GPUI gives the first keyboard focus, and with it the Space
        // key, to the last button that is not Cancel. Keep Both must be that button, because it
        // loses nothing. The first button would get the Return key, so it must not be Replace.
        // The document portal of a Flatpak only passes on the name that the user chose, so there
        // is no Keep Both. The portal exists on Linux only, so the macOS focus does not matter.
        let (detail, answers): (_, &[&str]) = if is_portal_document(destination) {
            (
                "A file with this name already exists in the folder you chose. Replacing it overwrites its contents. To keep it, cancel and choose another name with Browse\u{2026}.".to_owned(),
                &["Cancel", "Replace"],
            )
        } else {
            (
                format!(
                    "A file with this name already exists in {}. Replacing it overwrites its contents. Keep Both saves the export under a new name.",
                    folder.display()
                ),
                &["Cancel", "Replace", "Keep Both"],
            )
        };
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!("Replace \u{201c}{}\u{201d}?", name.display()),
            Some(&detail),
            answers,
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            let answer = answer.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                let Some(question) = this.export_questions.pop_front() else {
                    return;
                };
                let permission = match answer {
                    Ok(1) => Some(SavePermission::Replace(question.existing)),
                    Ok(2) => Some(SavePermission::KeepBoth),
                    _ => None,
                };
                if let Some(permission) = permission {
                    this.emit_command(AppCommand::ExportConversationToConfirmedPath {
                        window_id: this.state.window_id,
                        conversation_id: question.conversation_id,
                        format: question.format,
                        destination: question.destination,
                        permission,
                    });
                }
                this.ask_before_replacing_export(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Writes a picker result into `input`. Cancelling keeps the current text, and a picker that
    /// could not open (for example no file chooser portal on Linux) is reported to the user.
    fn apply_picked_path<E: std::fmt::Display>(
        &mut self,
        input: &Entity<InputState>,
        selection: Result<Option<std::path::PathBuf>, E>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match selection {
            Ok(Some(path)) => {
                let path = path.to_string_lossy().into_owned();
                input.update(cx, |s, cx| s.set_value(path, window, cx));
            }
            Ok(None) => return,
            Err(err) => self.state.push_notification(
                NotificationLevel::Error,
                "Could not open file picker",
                format!("Type or paste the path instead. ({err})"),
            ),
        }
        cx.notify();
    }

    /// Handles external file/folder paths dropped or pasted onto the thread/composer.
    pub fn handle_dropped_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        self.attach_paths(self.composer_target(), paths, cx);
    }

    /// Emits [`AppCommand::AttachFiles`] so all disk I/O runs off-thread on `ShaleEngine`.
    /// Folders come back as a proposal that the user must confirm in the composer.
    fn attach_paths(
        &mut self,
        target: ComposerTarget,
        paths: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let path_strings: Vec<String> = paths
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
            .collect();
        if path_strings.is_empty() {
            cx.notify();
            return;
        }
        self.emit_command(AppCommand::AttachFiles {
            target,
            paths: path_strings,
        });
        cx.notify();
    }

    /// Answers the folder prompt for `path`. Only a confirmed folder is sent to the
    /// engine for registration and indexing.
    pub(crate) fn resolve_folder_proposal(
        &mut self,
        path: &str,
        confirmed: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self
            .state
            .pending_folder_proposals
            .iter()
            .position(|proposal| proposal.path == path)
        else {
            return;
        };
        let proposal = self.state.pending_folder_proposals.remove(ix);
        if confirmed {
            self.state.push_notification(
                NotificationLevel::Info,
                "Indexing knowledge folder",
                format!("Queued {} for local knowledge indexing.", proposal.path),
            );
            self.emit_command(AppCommand::AddKnowledgeFolder {
                path: proposal.path,
            });
        }
        cx.notify();
    }

    /// Smart clipboard paste handler for the main composer textarea.
    ///
    /// One representation of the clipboard is used, chosen by `choose_paste_content`:
    ///
    /// - Copied OS file paths -> emits [`AppCommand::AttachFiles`].
    /// - Large text/code pastes (`> 20` lines or `> 2,000` chars) -> collapses into a
    ///   collapsible [`AttachmentKind::TextSnippet`] chip with one-click *Expand inline*.
    /// - Normal short text pastes return `false` so `Textarea` inserts inline as usual, also when
    ///   the clipboard holds an image of the same content.
    /// - Clipboard images -> appends an [`AttachmentKind::Image`] chip with dimensions & size.
    ///   BMP and TIFF are converted to PNG on a background thread first.
    pub fn handle_composer_paste(
        &mut self,
        item: &gpui_kit::ClipboardItem,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        const LARGE_PASTE_MAX_LINES: usize = 20;
        const LARGE_PASTE_MAX_CHARS: usize = 2_000;

        match choose_paste_content(item) {
            PasteContent::Files(paths) => {
                self.handle_dropped_paths(paths, cx);
                true
            }
            PasteContent::Text(text) => {
                let line_count = text.lines().count();
                let char_count = text.chars().count();
                if line_count <= LARGE_PASTE_MAX_LINES && char_count <= LARGE_PASTE_MAX_CHARS {
                    return false;
                }
                let size_bytes = text.len() as u64;
                self.state.attach_to_composer(Attachment {
                    id: AttachmentId::new(),
                    name: format!("Pasted snippet ({line_count} lines)"),
                    mime_type: "text/plain".into(),
                    kind: AttachmentKind::TextSnippet,
                    size_bytes,
                    path: None,
                    data_base64: Some(encode_base64(text.as_bytes())),
                });
                cx.notify();
                true
            }
            PasteContent::Images(images) => {
                for image in images {
                    self.paste_image(image, cx);
                }
                cx.notify();
                true
            }
            PasteContent::Nothing => false,
        }
    }

    /// Attaches one clipboard image, or explains in a toast why it cannot be attached.
    fn paste_image(&mut self, image: &gpui_kit::Image, cx: &mut Context<Self>) {
        match plan_image_paste(image.format, image.bytes.len()) {
            ImagePastePlan::AttachAsIs {
                mime_type,
                extension,
            } => {
                let id = AttachmentId::new();
                // Looks only at the header bytes of the picture already in memory.
                if let Some(size) = shale_core::ImageSize::from_bytes(&image.bytes) {
                    self.state.record_image_size(id, size);
                }
                self.state.attach_to_composer(pasted_image_attachment(
                    id,
                    &image.bytes,
                    mime_type,
                    extension,
                ));
            }
            ImagePastePlan::ConvertToPng(source_format) => {
                let id = AttachmentId::new();
                let target = self.composer_target();
                let into_edit = self.state.editing_message_id.is_some();
                let source = image.bytes.clone();
                let conversion = cx.background_executor().spawn(async move {
                    let png = transcode_to_png(&source, source_format)?;
                    // Base64 of an oversized image would be wasted work and memory.
                    Ok::<_, image::ImageError>(
                        (png.len() <= MAX_IMAGE_PASTE_BYTES)
                            .then(|| pasted_image_attachment(id, &png, "image/png", "png")),
                    )
                });
                self.state.pending_image_conversions.push(id);
                cx.spawn(async move |this, cx| {
                    let converted = conversion.await;
                    let _ = this.update(cx, |this, cx| {
                        if let Ok(Some(attachment)) = &converted
                            && let Some(size) = shale_core::inline_image_data(attachment)
                                .and_then(shale_core::ImageSize::from_base64)
                        {
                            this.state.record_image_size(id, size);
                        }
                        let limits = this.state.active_request_limits();
                        // The composer may hold another draft by now, so ask for the one that
                        // the image was pasted into.
                        let waiting = this.state.finish_image_conversion(id);
                        if waiting.is_none() && into_edit {
                            this.state.push_notification(
                                NotificationLevel::Warning,
                                "Pasted Image Not Attached",
                                "The edit it was pasted into ended before the image was ready.",
                            );
                            cx.notify();
                            return;
                        }
                        match (converted, waiting) {
                            (Ok(Some(attachment)), Some(attachments)) => {
                                match limits.check_new_attachment(attachments, &attachment) {
                                    Ok(()) => attachments.push(attachment),
                                    Err(refusal) => this
                                        .state
                                        .notify_attachment_refused(attachment.name, refusal),
                                }
                            }
                            (Ok(Some(attachment)), None) => {
                                this.attach_to_draft_of(target, attachment);
                            }
                            (Ok(None), _) => this.notify_pasted_image_too_large(),
                            (Err(error), _) => {
                                tracing::warn!(%error, "could not convert clipboard image to PNG");
                                this.state.push_notification(
                                    NotificationLevel::Warning,
                                    "Unsupported Image Format",
                                    "The clipboard image could not be converted to PNG.",
                                );
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            ImagePastePlan::TooLarge => self.notify_pasted_image_too_large(),
            ImagePastePlan::Unsupported => self.state.push_notification(
                NotificationLevel::Warning,
                "Unsupported Image Format",
                "Only PNG, JPEG, WebP, GIF, BMP, and TIFF clipboard images are supported.",
            ),
        }
    }

    fn notify_pasted_image_too_large(&mut self) {
        self.state.push_notification(
            NotificationLevel::Warning,
            "Image Too Large",
            format!(
                "Pasted image exceeds the {} MiB limit.",
                MAX_IMAGE_PASTE_BYTES / (1024 * 1024)
            ),
        );
    }

    /// Pastes clipboard text raw into the composer textarea at the current cursor/selection,
    /// bypassing large-paste chip collapse (`⌘⇧V` / `Ctrl+Shift+V`).
    ///
    /// Scoped strictly to when `composer_input` has focus so other inputs (Settings, Sidebar
    /// search, Rename, Quick Ask, In-Chat Find) are never hijacked.
    pub(crate) fn paste_raw_into_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self
            .composer_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            cx.propagate();
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.composer_input.update(cx, |s, cx| {
            if s.selected_range().is_empty() {
                s.insert(text, window, cx);
            } else {
                s.replace(text, window, cx);
            }
        });
        cx.notify();
    }

    /// Expands a collapsed [`AttachmentKind::TextSnippet`] chip inline into the composer textarea.
    pub(crate) fn expand_snippet_attachment_inline(
        &mut self,
        att_id: AttachmentId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self
            .state
            .composer_attachments
            .iter()
            .position(|a| a.id == att_id)
        else {
            return;
        };
        let Some(b64) = self.state.composer_attachments[idx].data_base64.as_deref() else {
            return;
        };
        let Some(decoded) = decode_base64_utf8(b64) else {
            return;
        };
        self.state.composer_attachments.remove(idx);
        if let Ok(mut cache) = self.composer_attachment_preview_cache.try_borrow_mut() {
            cache.remove(att_id);
        }
        if self.state.preview_attachment_id == Some(att_id) {
            self.state.preview_attachment_id = None;
        }
        let current = self.composer_input.read(cx).value().to_string();
        let next = if current.is_empty() {
            decoded
        } else if current.ends_with('\n') {
            format!("{current}{decoded}")
        } else {
            format!("{current}\n{decoded}")
        };
        self.composer_input.update(cx, |s, cx| {
            s.set_value(next, window, cx);
            s.focus(window, cx);
        });
        self.schedule_composer_draft_save(cx);
        cx.notify();
    }

    /// Selects a model inside Quick Ask's inline picker and refocuses the prompt input (#157).
    pub(crate) fn select_quick_ask_model(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let refusal = self.state.loading_message(NOTHING_CHANGED);
        self.state
            .select_quick_ask_model(provider_id, provider, model_id);
        if refusal.is_some() || !self.state.quick_ask.is_streaming {
            self.state.quick_ask.error = refusal;
        }
        let qa_input = self.ensure_quick_ask_input(window, cx);
        qa_input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Returns the card for a request with the model selected in Chat, see
    /// [`Self::request_provider_for`].
    pub(crate) fn chat_request_provider(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<Option<ProviderId>, ProviderChoiceError> {
        self.request_provider_for(&self.state.window_model(), cx)
    }

    /// Returns the card for a request with `model`.
    ///
    /// If the card is unclear, asks the user to choose. The caller must then send nothing and
    /// keep what the user typed.
    pub(crate) fn request_provider_for(
        &mut self,
        model: &ModelSelection,
        cx: &mut Context<Self>,
    ) -> Result<Option<ProviderId>, ProviderChoiceError> {
        if *model == self.state.window_model() {
            // First, because this text names the preset that led here.
            if self.refuse_undecided_provider(cx) {
                return Err(ProviderChoiceError::NotSetUp(model.provider));
            }
        } else if let Some(message) = self.state.loading_message(NOTHING_SENT) {
            self.ask_for_provider(message, cx);
            return Err(ProviderChoiceError::StillLoading);
        }
        let choice = if *model == self.state.window_model() {
            self.state.active_request_provider_id()
        } else {
            self.state.card_for_request(
                model.provider_id,
                model.provider,
                &model.model_id,
                self.state.model_params.local_only,
            )
        };
        if let Err(err) = choice {
            self.ask_for_provider(format!("{}: {err}", model.model_id), cx);
        }
        choice
    }

    fn ask_for_provider(&mut self, message: String, cx: &mut Context<Self>) {
        self.state
            .push_notification(NotificationLevel::Warning, "Choose a Provider", message);
        cx.notify();
    }

    /// Puts an Arena prompt that the engine did not send back into its composer, in front of what
    /// was typed since.
    fn restore_returned_arena_prompt(
        &mut self,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.ensure_arena_composer_input(window, cx);
        input.update(cx, |input, cx| {
            let typed = input.value();
            let text = if typed.trim().is_empty() {
                prompt
            } else {
                format!("{prompt}\n\n{typed}")
            };
            input.set_value(text, window, cx);
        });
    }

    /// Streams an ephemeral Quick Ask answer in place inside the Quick Ask card (#114).
    pub(crate) fn submit_quick_ask(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.submit_quick_ask_inner(false, cx);
    }

    /// Runs the Quick Ask request that was waiting for the over-budget confirmation.
    pub(crate) fn confirm_over_budget_quick_ask(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.state.quick_ask.pending_over_budget_confirm.take() {
            Some(QuickAskPaidAction::Ask) => self.submit_quick_ask_inner(true, cx),
            Some(QuickAskPaidAction::OpenInChat) => self.promote_quick_ask_inner(true, window, cx),
            None => {}
        }
    }

    /// Holds a Quick Ask request behind the over-budget confirmation when one is needed.
    /// Returns `true` when the caller must stop without sending.
    fn hold_quick_ask_over_budget(
        &mut self,
        action: QuickAskPaidAction,
        cx: &mut Context<Self>,
    ) -> bool {
        let quick_ask = &self.state.quick_ask;
        let may_cost_money = !self.state.is_free_request(
            quick_ask.provider_id,
            quick_ask.provider,
            &quick_ask.model_id,
        );
        let hold = self.state.requires_over_budget_confirm(may_cost_money);
        if hold {
            self.state.clear_over_budget_confirms();
            self.state.quick_ask.pending_over_budget_confirm = Some(action);
            cx.notify();
        }
        hold
    }

    fn submit_quick_ask_inner(&mut self, bypass_budget_confirm: bool, cx: &mut Context<Self>) {
        // A new question would replace the answer before it is stored.
        if self.standalone_save.is_some() {
            return;
        }
        let typed = self
            .quick_ask_input
            .as_ref()
            .map(|i| i.read(cx).value().to_string())
            .unwrap_or_default();
        let prompt = if typed.trim().is_empty() {
            self.state.quick_ask.prompt.clone()
        } else {
            typed
        };
        if prompt.trim().is_empty() {
            return;
        }

        self.state.quick_ask.model_picker_open = false;

        if let Some(message) = self.state.undecided_quick_ask_message() {
            self.state.quick_ask.prompt = prompt;
            self.state.quick_ask.error = Some(message);
            cx.notify();
            return;
        }
        if self.state.is_quick_ask_provider_missing_key() {
            let provider_label = self.state.quick_ask_provider_label();
            self.state.quick_ask.prompt = prompt;
            let error = format!(
                "{provider_label}: API key is not configured. Switch models or add a key in Settings → Providers."
            );
            self.state
                .announce_error(format!("Quick Ask error: {error}"));
            self.state.quick_ask.error = Some(error);
            cx.notify();
            return;
        }

        let provider_id = match self.state.quick_ask_request_provider_id() {
            Ok(id) => id,
            Err(err) => {
                self.state.quick_ask.prompt = prompt;
                self.state.quick_ask.error =
                    Some(format!("{}: {err}", self.state.quick_ask.model_id));
                cx.notify();
                return;
            }
        };

        if !bypass_budget_confirm && self.hold_quick_ask_over_budget(QuickAskPaidAction::Ask, cx) {
            return;
        }
        self.state.quick_ask.pending_over_budget_confirm = None;

        let request_id = self.state.quick_ask.next_request_id.max(1);
        self.state.quick_ask.next_request_id = request_id.saturating_add(1);
        let source = self.state.quick_ask_source(provider_id);

        self.standalone_save_failed = false;
        self.state.quick_ask.clear_answer();
        self.state.quick_ask.answered_by = Some(Box::new(source.clone()));
        self.state.quick_ask.prompt = prompt.clone();
        self.state.quick_ask.answered_prompt = Some(prompt.clone());
        self.state.quick_ask.is_streaming = true;
        self.state.quick_ask.active_request_id = Some(request_id);
        let model = self.state.quick_ask_model_short_name();
        self.state.announce_start(
            AnnouncedAction::QuickAsk(request_id),
            format!("Response started — {model}"),
        );

        self.emit_command(AppCommand::RunQuickAsk {
            window_id: self.state.window_id,
            request_id,
            prompt,
            provider_id,
            provider: source.model.provider,
            model_id: source.model.model_id,
            params: source.params,
        });
        cx.notify();
    }

    /// Cancels any active in-place Quick Ask stream without dismissing the card (#114).
    pub(crate) fn cancel_quick_ask(&mut self, cx: &mut Context<Self>) {
        if self.state.quick_ask.is_streaming || self.state.quick_ask.active_request_id.is_some() {
            let request_id = self.state.quick_ask.active_request_id.take();
            self.state.quick_ask.stopped_request_id = request_id;
            self.state.quick_ask.is_streaming = false;
            self.state.quick_ask.response_status = Some(shale_core::MessageStatus::Cancelled);
            let model = self.state.quick_ask_model_short_name();
            self.state
                .announce_response_end(&shale_core::MessageStatus::Cancelled, &model);
            self.emit_command(AppCommand::CancelQuickAsk {
                window_id: self.state.window_id,
                request_id,
            });
            cx.notify();
        }
    }

    /// Promotes Quick Ask into Chat mode (and triggers generation when no clean matching answer exists) (#29).
    ///
    /// The question is the one whose answer is on screen, whatever the input holds by now. Text
    /// typed since then becomes the unsent draft of the opened chat.
    pub(crate) fn promote_quick_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.promote_quick_ask_inner(false, window, cx);
    }

    fn promote_quick_ask_inner(
        &mut self,
        bypass_budget_confirm: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.standalone_save.is_some() {
            return;
        }
        let typed = self
            .quick_ask_input
            .as_ref()
            .map(|i| i.read(cx).value().to_string())
            .unwrap_or_default();
        let on_screen = self.state.quick_ask.question_on_screen().map(str::to_owned);
        let shows_answer = on_screen.is_some();
        let unsent_draft = on_screen
            .as_deref()
            .filter(|question| !typed.trim().is_empty() && question.trim() != typed.trim())
            .map(|_| typed.clone());
        let prompt = on_screen.unwrap_or_else(|| {
            if typed.trim().is_empty() {
                self.state.quick_ask.prompt.clone()
            } else {
                typed
            }
        });
        if prompt.trim().is_empty() {
            return;
        }
        self.state.quick_ask.model_picker_open = false;
        let standalone = self.state.standalone_quick_ask;
        // Only promote the in-place answer when it cleanly completed for this exact prompt.
        // Mid-stream, cancelled, or errored answers stream fresh in the new conversation.
        let can_promote_answer = self.state.quick_ask.has_promotable_answer_for(&prompt);
        // Promoting a finished answer only saves it, and so does a standalone window with any
        // answer that was asked for; anything else needs a provider and streams (and bills) a
        // new one.
        let only_saves =
            can_promote_answer || (standalone && self.state.quick_ask.was_asked(&prompt));
        if !only_saves && let Some(message) = self.state.undecided_quick_ask_message() {
            if !shows_answer {
                self.state.quick_ask.prompt = prompt;
            }
            self.state.quick_ask.error = Some(message);
            cx.notify();
            return;
        }
        // Saving text that already arrived needs no key, whatever state it ended in.
        let can_save_partial = standalone
            && self.state.quick_ask.was_asked(&prompt)
            && !self.state.quick_ask.response.trim().is_empty();
        if !can_promote_answer
            && !can_save_partial
            && self.state.is_quick_ask_provider_missing_key()
        {
            let provider_label = self.state.quick_ask_provider_label();
            if !shows_answer {
                self.state.quick_ask.prompt = prompt;
            }
            let error = format!(
                "{provider_label}: API key is not configured. Switch models or add a key in Settings → Providers."
            );
            self.state
                .announce_error(format!("Quick Ask error: {error}"));
            self.state.quick_ask.error = Some(error);
            cx.notify();
            return;
        }
        // An answer is only saved, with what wrote it. Anything else is sent and needs a card.
        let answered_by = self
            .state
            .quick_ask
            .answered_by
            .clone()
            .filter(|_| only_saves);
        let source = if let Some(source) = answered_by {
            *source
        } else {
            let provider_id = match self.state.quick_ask_request_provider_id() {
                Ok(id) => id,
                // The chat says which card it needs once the user continues it.
                Err(_) if only_saves => {
                    let id = self.state.quick_ask.provider_id;
                    id.or(Some(ProviderId::UNRESOLVED))
                }
                Err(err) => {
                    if !shows_answer {
                        self.state.quick_ask.prompt = prompt;
                    }
                    self.state.quick_ask.error =
                        Some(format!("{}: {err}", self.state.quick_ask.model_id));
                    cx.notify();
                    return;
                }
            };
            self.state.quick_ask_source(provider_id)
        };
        if !only_saves
            && !bypass_budget_confirm
            && self.hold_quick_ask_over_budget(QuickAskPaidAction::OpenInChat, cx)
        {
            return;
        }
        self.state.quick_ask.pending_over_budget_confirm = None;
        self.cancel_quick_ask(cx);
        // `quick_ask.prompt` mirrors the input. Writing the question on screen there would look
        // like an edit on the next render and clear the answer.
        if !shows_answer {
            self.state.quick_ask.prompt = prompt.clone();
        }
        if standalone {
            self.save_standalone_quick_ask(prompt, source, unsent_draft, cx);
            return;
        }
        if unsent_draft.is_some() {
            // Moved, not copied, so the text is not asked again when Quick Ask reopens.
            self.state.quick_ask.prompt.clear();
            if let Some(input) = &self.quick_ask_input {
                input.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
        let response = if can_promote_answer {
            self.state.quick_ask.response.clone()
        } else {
            String::new()
        };
        let usage = if can_promote_answer {
            self.state.quick_ask.usage
        } else {
            None
        };
        let latency = if can_promote_answer {
            self.state.quick_ask.latency
        } else {
            None
        };
        let pricing = if can_promote_answer {
            self.state.quick_ask.pricing
        } else {
            None
        };
        let kept = Box::new(self.state.quick_ask.clone());

        // Clear stale answer state so reopening Quick Ask never pairs an old answer with a new prompt.
        self.state.quick_ask.clear_answer();
        self.standalone_save_failed = false;

        if response.trim().is_empty() {
            // The engine creates a persisted conversation and immediately streams a reply.
            let request_id = self.state.begin_create_conversation();
            let title: String = prompt.chars().take(48).collect();
            self.state.pending_sends.push(PendingSend {
                request_id,
                content: prompt.clone(),
                attachments: Vec::new(),
                provider_id: source.model.provider_id,
                provider: source.model.provider,
                model_id: source.model.model_id.clone(),
                params: source.params.clone(),
                use_knowledge: false,
                knowledge_overrides: self.state.draft_knowledge_overrides.clone(),
            });
            let conversation_id = ConversationId::new();
            self.emit_command(AppCommand::StartConversation {
                request_id: Some(request_id),
                conversation_id,
                title: Some(title),
                folder_id: None,
                selection: Some((source.model.clone(), source.params.clone())),
                preset_id: self.state.preset_for_command(source.preset_id),
                content: prompt,
                attachments: Vec::new(),
                provider_id: source.model.provider_id,
                provider: source.model.provider,
                model_id: source.model.model_id,
                params: source.params,
                use_knowledge: false,
                knowledge_overrides: self.state.draft_knowledge_overrides.clone(),
            });
            self.composer_message_sent(conversation_id, cx);
            if let Some(text) = unsent_draft {
                self.keep_quick_ask_draft(conversation_id, Some(request_id), text);
            }
        } else {
            let answer = PromotedAnswer {
                text: response,
                status: shale_core::MessageStatus::Complete,
                usage,
                latency,
                pricing,
            };
            let conversation_id =
                self.emit_promotion(prompt, source, Some(answer), unsent_draft.clone(), false);
            self.promoting_quick_ask = Some((conversation_id, kept));
            if let Some(text) = unsent_draft {
                self.keep_quick_ask_draft(conversation_id, None, text);
            }
        }

        // Cmd/Ctrl+Enter may still be held, and must not send the draft in the chat composer too.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        self.set_mode(AppMode::Chat, window, cx);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Drops the kept answer once its chat is stored, or shows it again if that failed.
    fn settle_quick_ask_promotion(&mut self, event: &CoreEvent) {
        let failed = match event {
            CoreEvent::ConversationLoaded { tree } => Some((tree.conversation().id, false)),
            CoreEvent::QuickAskPromotionFailed {
                conversation_id, ..
            } => Some((*conversation_id, true)),
            _ => None,
        };
        let Some((_, failed)) = failed.filter(|(id, _)| {
            self.promoting_quick_ask
                .as_ref()
                .is_some_and(|(promoting, _)| promoting == id)
        }) else {
            return;
        };
        let kept = self.promoting_quick_ask.take();
        if let Some((_, kept)) = kept.filter(|_| failed) {
            let quick_ask = &mut self.state.quick_ask;
            // A question asked since then has its own answer.
            if quick_ask.answered_prompt.is_none() {
                quick_ask.answered_prompt = kept.answered_prompt;
                quick_ask.response = kept.response;
                quick_ask.response_status = kept.response_status;
                quick_ask.usage = kept.usage;
                quick_ask.latency = kept.latency;
                quick_ask.answered_by = kept.answered_by;
                quick_ask.pricing = kept.pricing;
                quick_ask.provider_id = kept.provider_id;
                quick_ask.provider = kept.provider;
                quick_ask.model_id = kept.model_id;
                quick_ask.custom_model_selected = kept.custom_model_selected;
                self.standalone_save_failed = true;
            }
        }
    }

    /// Saves the standalone window's exchange as a conversation. The window has no thread to
    /// stream a fresh reply into, so an unfinished answer is kept with its status. It closes
    /// once the engine confirms the save, and until then the answer stays on screen.
    fn save_standalone_quick_ask(
        &mut self,
        prompt: String,
        source: AnswerSource,
        unsent_draft: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let quick_ask = &self.state.quick_ask;
        let answer = quick_ask.was_asked(&prompt).then(|| PromotedAnswer {
            text: quick_ask.response.clone(),
            status: quick_ask
                .response_status
                .clone()
                .unwrap_or(shale_core::MessageStatus::Cancelled),
            usage: quick_ask.usage,
            latency: quick_ask.latency,
            pricing: quick_ask.pricing,
        });
        self.standalone_save =
            Some(self.emit_promotion(prompt, source, answer, unsent_draft, false));
        cx.notify();
    }

    /// Allocates a `ConversationId` for a promoted Quick Ask or Arena exchange and
    /// sends it to the engine. [`Self::emit_command`] records it as pending so the
    /// multi-window `ConversationLoaded` filter switches this window directly to
    /// the promoted thread while leaving other windows on their own selections.
    fn emit_promote_to_chat(
        &mut self,
        prompt: String,
        answer: PromotedAnswer,
        source: AnswerSource,
        is_from_outside: bool,
    ) -> ConversationId {
        self.emit_promotion(prompt, source, Some(answer), None, is_from_outside)
    }

    /// Emits the promotion itself. Without an `answer` the engine asks the prompt.
    fn emit_promotion(
        &mut self,
        prompt: String,
        source: AnswerSource,
        answer: Option<PromotedAnswer>,
        unsent_draft: Option<String>,
        is_from_outside: bool,
    ) -> ConversationId {
        // The ID is what marks the text of a chat as imported.
        let conversation_id = if is_from_outside {
            ConversationId::new_foreign()
        } else {
            ConversationId::new()
        };
        if !self.state.standalone_quick_ask {
            self.discard_dictation_when_leaving_chat(Some(conversation_id));
            self.state.highlighted_message_id = None;
        }
        let (response, response_status, usage, latency, pricing) = match answer {
            Some(answer) => (
                answer.text,
                Some(answer.status),
                answer.usage,
                answer.latency,
                answer.pricing,
            ),
            None => (String::new(), None, None, None, None),
        };
        self.emit_command(AppCommand::PromoteQuickAsk {
            window_id: self.state.window_id,
            conversation_id: Some(conversation_id),
            prompt,
            response,
            response_status,
            unsent_draft,
            provider_id: source.model.provider_id,
            provider: source.model.provider,
            model_id: source.model.model_id,
            model_chosen: source.model.chosen_by_user,
            params: source.params,
            usage,
            latency,
            pricing,
            preset_id: self.state.preset_for_command(source.preset_id),
        });
        conversation_id
    }

    /// Transfers Quick Ask's prompt into the Arena composer and opens Arena mode (#29).
    pub(crate) fn open_quick_ask_in_arena(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self
            .quick_ask_input
            .as_ref()
            .map(|i| i.read(cx).value().to_string())
            .unwrap_or_default();
        let prompt = if typed.trim().is_empty() {
            self.state.quick_ask.prompt.clone()
        } else {
            typed
        };
        self.cancel_quick_ask(cx);
        self.state.quick_ask.model_picker_open = false;
        self.state.quick_ask.pending_over_budget_confirm = None;
        self.state.quick_ask.clear_answer();
        let arena_input = self.ensure_arena_composer_input(window, cx);
        if !prompt.trim().is_empty() {
            self.state.quick_ask.prompt = prompt.clone();
            arena_input.update(cx, |s, cx| {
                s.set_value(prompt, window, cx);
            });
        }
        self.set_mode(AppMode::Arena, window, cx);
        arena_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Closes the topmost transient layer inside the Quick Ask card (model picker, then the
    /// over-budget confirmation). Returns `false` when there is none and Escape should
    /// dismiss the card itself.
    fn dismiss_quick_ask_transient(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let quick_ask = &mut self.state.quick_ask;
        if quick_ask.model_picker_open {
            quick_ask.model_picker_open = false;
        } else if quick_ask.pending_over_budget_confirm.is_some()
            || self.state.active_pending_paid_command().is_some()
        {
            self.state.clear_over_budget_confirms();
        } else {
            return false;
        }
        self.ensure_quick_ask_input(window, cx)
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
        true
    }

    /// Dismisses Quick Ask overlay (or closes the window in standalone `--quick-ask` mode) (#29).
    pub(crate) fn dismiss_quick_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_quick_ask(cx);
        self.state.quick_ask.model_picker_open = false;
        self.state.quick_ask.pending_over_budget_confirm = None;
        self.state.quick_ask.clear_answer();
        if self.state.standalone_quick_ask {
            window.remove_window();
            return;
        }
        self.state.quick_ask_open = false;
        if self.state.mode != AppMode::Chat {
            // The card was the only place that showed this question.
            self.state.pending_paid_command = None;
        }
        if let Some(prev) = self.quick_ask_previous_focus.take() {
            prev.focus(window, cx);
        } else {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// Opens the Command Palette overlay with a cleared query and focuses its search input.
    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.capture_dialog_overlay_origin(window, cx);
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.notification_history_open = false;
        self.state.command_palette_open = true;
        self.palette_opened_for_tool_call = self.state.first_pending_tool_call_id();
        self.state.command_palette_query.clear();
        self.reset_palette_selection();
        self.state.command_palette_no_match_feedback = false;
        self.palette_model_rows.take();
        let palette_input = self.ensure_palette_input(window, cx);
        palette_input.update(cx, |input, cx| {
            if !input.value().is_empty() {
                input.set_value("", window, cx);
            }
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Closes the Command Palette overlay and clears its query, selection, and feedback state.
    ///
    /// Leaves focus alone: callers follow with [`Self::restore_dialog_overlay_origin`] unless
    /// another view takes focus.
    pub(crate) fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.command_palette_open = false;
        self.palette_model_rows.take();
        self.state.command_palette_query.clear();
        self.reset_palette_selection();
        self.state.command_palette_no_match_feedback = false;
        if let Some(palette_input) = &self.palette_input {
            palette_input.update(cx, |input, cx| {
                if !input.value().is_empty() {
                    input.set_value("", window, cx);
                }
            });
        }
    }

    /// Opens the filterable, provider-grouped model picker overlay for `target`.
    pub fn open_model_picker(
        &mut self,
        target: ModelPickerTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(target, ModelPickerTarget::ArenaSlot(_)) && self.state.is_arena_streaming() {
            return;
        }
        self.capture_dialog_overlay_origin(window, cx);
        self.close_command_palette(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.notification_history_open = false;
        self.state.slash_menu_open = false;
        self.state.model_picker_target = Some(target);
        self.state.model_picker_query.clear();
        self.state.model_picker_selected = 0;
        self.scroll_model_picker_to_top();
        let picker_input = self.ensure_model_picker_input(window, cx);
        picker_input.update(cx, |input, cx| {
            if !input.value().is_empty() {
                input.set_value("", window, cx);
            }
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Closes the model picker overlay and clears its query and selection state.
    ///
    /// Leaves focus alone, like [`Self::close_command_palette`].
    pub(crate) fn close_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.model_picker_target = None;
        self.state.model_picker_query.clear();
        self.state.model_picker_selected = 0;
        if let Some(picker_input) = &self.model_picker_input {
            picker_input.update(cx, |input, cx| {
                if !input.value().is_empty() {
                    input.set_value("", window, cx);
                }
            });
        }
    }

    /// Moves the keyboard highlight inside the model picker overlay.
    pub(crate) fn move_model_picker_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let matches = self.model_picker_matches(cx);
        let len = matches.len();
        if len == 0 {
            self.state.model_picker_selected = 0;
            return;
        }
        let cur = self.state.model_picker_selected.min(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.select_model_picker_position(next, &matches, cx);
    }

    /// Returns the models matching the text in the model picker's search input.
    pub(crate) fn model_picker_matches(&self, cx: &App) -> Arc<ModelPickerMatches> {
        match &self.model_picker_input {
            Some(input) => self.state.model_picker_matches(&input.read(cx).value()),
            None => self
                .state
                .model_picker_matches(&self.state.model_picker_query),
        }
    }

    pub(crate) fn scroll_model_picker_to_top(&mut self) {
        self.model_picker_mark = overlays::ModelPickerMark::Moved;
        self.model_picker_scroll.set_offset(point(px(0.), px(0.)));
        // Replaces a scroll to a row of the previous list that has not been drawn yet.
        self.model_picker_scroll
            .scroll_to_item(0, ScrollStrategy::Nearest);
    }

    /// Requests a scroll just far enough to show the model at `position` in the next frame.
    fn scroll_to_model_picker_position(&self, position: usize, matches: &ModelPickerMatches) {
        // The first model brings the heading above it into view too.
        let row = if position == 0 {
            Some(0)
        } else {
            matches.row_of(position)
        };
        if let Some(row) = row {
            self.model_picker_scroll
                .scroll_to_item(row, ScrollStrategy::Nearest);
        }
    }

    /// Highlights the model at `position` and scrolls just far enough to show it.
    fn select_model_picker_position(
        &mut self,
        position: usize,
        matches: &ModelPickerMatches,
        cx: &mut Context<Self>,
    ) {
        self.state.model_picker_selected = position;
        // A move that starts from a replaced mark the user has not seen is no choice either.
        if self.model_picker_mark != overlays::ModelPickerMark::Replaced {
            self.model_picker_mark = overlays::ModelPickerMark::Moved;
        }
        self.scroll_to_model_picker_position(position, matches);
        cx.notify();
    }

    /// Records that the highlighted model is part of the frame being drawn.
    pub(crate) fn note_model_picker_mark_drawn(&mut self, window: &mut Window, cx: &Context<Self>) {
        if self.model_picker_mark != overlays::ModelPickerMark::Replaced {
            self.model_picker_mark = overlays::ModelPickerMark::Shown;
            return;
        }
        // GPUI also draws a changed window right before it handles a key, without presenting it.
        // Only at the next frame has the user had a chance to see the new mark.
        cx.on_next_frame(window, |this, _, _| {
            if this.model_picker_mark == overlays::ModelPickerMark::Replaced {
                this.model_picker_mark = overlays::ModelPickerMark::Shown;
            }
        });
    }

    /// Moves the highlight for Page Up, Page Down, Home and End while the picker's input is
    /// focused. Unlike the arrow keys these stop at both ends. Returns whether `key` was used.
    /// Without a result it is not, so that Home and End move the text cursor of the search field.
    fn page_model_picker_selection(
        &mut self,
        key: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !matches!(key, "home" | "end" | "pageup" | "pagedown")
            || self.state.model_picker_target.is_none()
            || !self
                .model_picker_input
                .as_ref()
                .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window))
        {
            return false;
        }
        let matches = self.model_picker_matches(cx);
        let Some(last) = matches.len().checked_sub(1) else {
            return false;
        };
        let current = self.state.model_picker_selected.min(last);
        let page = overlays::model_picker_page_len(self.model_picker_scroll.bounds().size.height);
        let next = match key {
            "home" => 0,
            "end" => last,
            "pageup" => current.saturating_sub(page),
            _ => (current + page).min(last),
        };
        self.select_model_picker_position(next, &matches, cx);
        true
    }

    /// Keeps the same model highlighted, at the same place on screen, when an event has changed the
    /// list while the picker is open. If that model is gone, the nearest one left takes the mark,
    /// is scrolled into view, and cannot be picked with Return before it was on screen as marked.
    fn keep_model_picker_selection(&mut self, shown: &Arc<ModelPickerMatches>, cx: &App) {
        let matches = self.model_picker_matches(cx);
        if Arc::ptr_eq(shown, &matches) {
            return;
        }
        let old = self
            .state
            .model_picker_selected
            .min(shown.len().saturating_sub(1));
        let nearest = shown.nearest_in(old, &matches);
        let new = nearest.map_or(0, |(_, new)| new);
        self.state.model_picker_selected = new;
        if let Some((near, new)) = nearest {
            let mut offset = self.model_picker_scroll.offset();
            offset.y += overlays::model_picker_option_top(shown, near)
                - overlays::model_picker_option_top(&matches, new);
            self.model_picker_scroll.set_offset(offset);
        }
        if nearest.is_none_or(|(near, _)| near != old) {
            self.model_picker_mark = overlays::ModelPickerMark::Replaced;
        }
        // A scroll that was not drawn yet still names a row of the old list, so request it again.
        // A mark that was already shown stays put, as the user may have scrolled away from it.
        if self.model_picker_mark != overlays::ModelPickerMark::Shown {
            self.scroll_to_model_picker_position(new, &matches);
        }
    }

    /// Applies `option` to the current [`ModelPickerTarget`] and closes the picker.
    pub(crate) fn apply_model_picker_option(
        &mut self,
        option: &ModelPickerOption,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.state.model_picker_target else {
            return;
        };
        match target {
            _ if self.refuse_choice_while_loading(cx) => {}
            ModelPickerTarget::ActiveChat => {
                self.state.select_model_with_provider(
                    option.provider_id,
                    option.provider,
                    option.model_id.clone(),
                );
                self.bind_active_conversation();
                self.persist_preferences();
            }
            ModelPickerTarget::ArenaSlot(slot_idx) => {
                self.state.set_arena_slot_model(
                    slot_idx,
                    option.provider_id,
                    option.provider,
                    option.model_id.clone(),
                );
            }
        }
        self.close_model_picker(window, cx);
        self.restore_dialog_overlay_origin(window, cx);
        cx.notify();
    }

    /// Applies the currently highlighted option in the model picker overlay.
    pub(crate) fn apply_selected_model_picker_option(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.model_picker_target.is_none()
            || self.model_picker_mark == overlays::ModelPickerMark::Replaced
        {
            return;
        }
        let matches = self.model_picker_matches(cx);
        let idx = self
            .state
            .model_picker_selected
            .min(matches.len().saturating_sub(1));
        if let Some(opt) = matches.option_at(idx) {
            self.apply_model_picker_option(opt, window, cx);
        }
    }

    /// Opens the Global Search overlay and focuses its search input.
    pub fn open_global_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.capture_dialog_overlay_origin(window, cx);
        self.close_command_palette(window, cx);
        self.close_quick_ask_state(cx);
        self.close_model_picker(window, cx);
        self.state.keyboard_cheatsheet_open = false;
        self.state.notification_history_open = false;
        self.state.global_search_open = true;
        self.state.global_search_selected = 0;
        let search_input = self.ensure_global_search_input(window, cx);
        search_input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Returns `true` when keyboard focus is on a Global Search control other than its input.
    fn is_global_search_filter_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.dialog_overlay_focus.contains_focused(window, cx)
            && !self.dialog_overlay_focus.is_focused(window)
            && self
                .global_search_input
                .as_ref()
                .is_none_or(|input| !input.read(cx).focus_handle(cx).is_focused(window))
    }

    /// Opens the floating In-Chat Find bar (`Cmd/Ctrl-F`) and focuses its search input.
    pub fn open_in_chat_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_command_palette(window, cx);
        self.close_quick_ask_state(cx);
        self.close_model_picker(window, cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.dialog_overlay_origin = None;
        self.state.notification_history_open = false;
        let was_open = self.state.in_chat_find_open;
        let old_rows = if was_open {
            self.state.in_chat_find_matched_rows.clone()
        } else {
            Vec::new()
        };
        self.state.in_chat_find_open = true;
        self.state.recompute_in_chat_find_matches();
        self.sync_highlighted_in_chat_match();
        let new_rows = self.state.in_chat_find_matched_rows.clone();
        if !was_open || old_rows != new_rows {
            self.remeasure_changed_find_rows(&old_rows, &new_rows, cx);
        }
        self.state.announce_in_chat_find_counter();
        self.scroll_to_current_in_chat_match(cx);
        let find_input = self.ensure_in_chat_find_input(window, cx);
        find_input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Closes the floating In-Chat Find bar and returns keyboard focus to the root view.
    pub fn close_in_chat_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_in_chat_find_state(cx);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Updates In-Chat Find query, recomputes matches, and remeasures only affected rows.
    fn apply_in_chat_find_query_change(&mut self, query: String, cx: &mut Context<Self>) {
        if query == self.state.in_chat_find_query {
            return;
        }
        let old_rows = self.state.in_chat_find_matched_rows.clone();
        let old_matches = self.state.in_chat_find_matches.clone();
        self.state.in_chat_find_query = query;
        self.state.in_chat_find_current = 0;
        self.state.recompute_in_chat_find_matches();
        self.sync_highlighted_in_chat_match();
        if old_matches != self.state.in_chat_find_matches {
            let new_rows = self.state.in_chat_find_matched_rows.clone();
            self.remeasure_changed_find_rows(&old_rows, &new_rows, cx);
        }
        self.state.announce_in_chat_find_counter();
        self.scroll_to_current_in_chat_match(cx);
    }

    /// Closes In-Chat Find state, collapses any reasoning drawers auto-expanded by Find,
    /// and remeasures only the previously highlighted or auto-expanded rows.
    fn close_in_chat_find_state(&mut self, cx: &mut Context<Self>) {
        let mut affected_rows = self.state.in_chat_find_matched_rows.clone();
        if !self.state.in_chat_find_auto_expanded_reasoning.is_empty() {
            let auto_expanded: Vec<MessageId> = self
                .state
                .in_chat_find_auto_expanded_reasoning
                .drain()
                .collect();
            for msg_id in &auto_expanded {
                self.state.expanded_reasoning.remove(msg_id);
            }
            for (row_ix, msg) in self.state.active_messages().iter().enumerate() {
                if auto_expanded.contains(&msg.id) {
                    affected_rows.push(row_ix);
                }
            }
            affected_rows.sort_unstable();
            affected_rows.dedup();
        }
        self.state.in_chat_find_open = false;
        self.state.highlighted_message_id = None;
        self.remeasure_changed_find_rows(&affected_rows, &[], cx);
    }

    /// Remeasures only the union of `old_rows` and `new_rows` (both sorted and deduplicated),
    /// coalescing adjacent row indices into contiguous `remeasure_items` ranges.
    fn remeasure_changed_find_rows(
        &mut self,
        old_rows: &[usize],
        new_rows: &[usize],
        cx: &mut Context<Self>,
    ) {
        if old_rows.is_empty() && new_rows.is_empty() {
            return;
        }
        let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
        let mut push_row = |row: usize| {
            if let Some(last) = ranges.last_mut()
                && last.end == row
            {
                last.end = row + 1;
            } else if ranges.last().is_none_or(|last| last.end < row) {
                ranges.push(row..row + 1);
            }
        };
        let (mut i, mut j) = (0usize, 0usize);
        while i < old_rows.len() && j < new_rows.len() {
            match old_rows[i].cmp(&new_rows[j]) {
                std::cmp::Ordering::Less => {
                    push_row(old_rows[i]);
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    push_row(new_rows[j]);
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    push_row(old_rows[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
        for &row in &old_rows[i..] {
            push_row(row);
        }
        for &row in &new_rows[j..] {
            push_row(row);
        }

        if ranges.is_empty() {
            return;
        }
        self.scroller.update(cx, |s, cx| {
            for range in ranges {
                s.remeasure_items(range, cx);
            }
        });
    }

    /// Advances In-Chat Find to the next occurrence and scrolls `MessageScroller` directly to it.
    pub fn in_chat_find_next(&mut self, cx: &mut Context<Self>) {
        let len = self.state.in_chat_find_matches.len();
        if len == 0 {
            return;
        }
        self.state.in_chat_find_current = (self.state.in_chat_find_current + 1) % len;
        let expanded_changed = self.sync_highlighted_in_chat_match();
        if expanded_changed && let Some(m) = self.state.current_in_chat_find_match() {
            self.scroller
                .update(cx, |s, cx| s.remeasure_items(m.row_ix..m.row_ix + 1, cx));
        }
        self.state.announce_in_chat_find_counter();
        self.scroll_to_current_in_chat_match(cx);
        cx.notify();
    }

    /// Steps In-Chat Find to the previous occurrence and scrolls `MessageScroller` directly to it.
    pub fn in_chat_find_prev(&mut self, cx: &mut Context<Self>) {
        let len = self.state.in_chat_find_matches.len();
        if len == 0 {
            return;
        }
        self.state.in_chat_find_current = (self.state.in_chat_find_current + len - 1) % len;
        let expanded_changed = self.sync_highlighted_in_chat_match();
        if expanded_changed && let Some(m) = self.state.current_in_chat_find_match() {
            self.scroller
                .update(cx, |s, cx| s.remeasure_items(m.row_ix..m.row_ix + 1, cx));
        }
        self.state.announce_in_chat_find_counter();
        self.scroll_to_current_in_chat_match(cx);
        cx.notify();
    }

    /// Syncs `highlighted_message_id` to the active occurrence and expands collapsible
    /// reasoning when the active occurrence resides inside `Message::reasoning`.
    /// Returns `true` if a collapsed reasoning section was newly expanded.
    fn sync_highlighted_in_chat_match(&mut self) -> bool {
        let current = self.state.current_in_chat_find_match();
        self.state.highlighted_message_id = current.map(|m| m.message_id);
        if let Some(m) = current
            && m.field == InChatFindField::Reasoning
            && self.state.expanded_reasoning.insert(m.message_id)
        {
            self.state
                .in_chat_find_auto_expanded_reasoning
                .insert(m.message_id);
            return true;
        }
        false
    }

    fn scroll_to_current_in_chat_match(&mut self, cx: &mut Context<Self>) {
        let Some(m) = self.state.current_in_chat_find_match() else {
            return;
        };
        let offset_in_item = self
            .state
            .active_messages()
            .get(m.row_ix)
            .map(|msg| estimate_in_chat_match_offset_px(msg, m))
            .unwrap_or_else(|| px(0.));
        self.scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                ListOffset {
                    item_ix: m.row_ix,
                    offset_in_item,
                },
                cx,
            );
        });
    }

    /// Proportionally synchronizes all other Arena column scroll handles to match `source_idx`.
    ///
    /// Protected by a re-entrancy guard so syncing never triggers feedback loops.
    pub fn sync_arena_scroll_from(&mut self, source_idx: usize) {
        if !self.state.arena_sync_scroll || self.arena_sync_in_progress {
            return;
        }
        let Some(src_handle) = self.arena_scroll_handles.get(source_idx) else {
            return;
        };

        self.arena_sync_in_progress = true;
        let src_offset = src_handle.offset();
        let src_y = (-f32::from(src_offset.y)).max(0.0);
        let src_max = f32::from(src_handle.max_offset().y).max(0.0);
        let ratio = if src_max > 0.0 {
            Some((src_y / src_max).clamp(0.0, 1.0))
        } else {
            None
        };

        for (idx, handle) in self.arena_scroll_handles.iter().enumerate() {
            if idx == source_idx {
                if let Some(slot) = self.arena_last_offsets.get_mut(idx) {
                    *slot = f32::from(src_offset.y);
                }
                continue;
            }
            let cur = handle.offset();
            let dst_max = f32::from(handle.max_offset().y).max(0.0);
            let target_y = match ratio {
                Some(r) if dst_max > 0.0 => -(r * dst_max),
                Some(_) => f32::from(src_offset.y),
                None => {
                    if dst_max > 0.0 {
                        f32::from(src_offset.y).clamp(-dst_max, 0.0)
                    } else {
                        f32::from(src_offset.y)
                    }
                }
            };
            if (f32::from(cur.y) - target_y).abs() > 0.25 {
                handle.set_offset(point(cur.x, px(target_y)));
            }
            if let Some(slot) = self.arena_last_offsets.get_mut(idx) {
                *slot = target_y;
            }
        }
        self.arena_sync_in_progress = false;
    }

    /// Scrolls every Arena column back to the top without triggering proportional sync.
    fn reset_arena_scroll(&mut self) {
        for (handle, last_offset) in self
            .arena_scroll_handles
            .iter()
            .zip(&mut self.arena_last_offsets)
        {
            handle.set_offset(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(0.)));
            *last_offset = 0.0;
        }
    }

    fn sync_arena_scroll_from_drift(&mut self) {
        if self.state.mode != AppMode::Arena || self.arena_sync_in_progress {
            return;
        }
        let mut drifted_idx: Option<usize> = None;
        for (idx, handle) in self.arena_scroll_handles.iter().enumerate() {
            let current_y = f32::from(handle.offset().y);
            let prev_y = self.arena_last_offsets.get(idx).copied().unwrap_or(0.0);
            if (current_y - prev_y).abs() > 0.25 {
                drifted_idx = Some(idx);
                break;
            }
        }
        if let Some(source_idx) = drifted_idx {
            if self.state.arena_sync_scroll {
                self.sync_arena_scroll_from(source_idx);
            } else {
                for (idx, handle) in self.arena_scroll_handles.iter().enumerate() {
                    if let Some(slot) = self.arena_last_offsets.get_mut(idx) {
                        *slot = f32::from(handle.offset().y);
                    }
                }
            }
        }
    }

    /// Takes over new Quick Ask input text. An answer to another question is cleared, unless it
    /// is still arriving or still has to be saved.
    fn apply_quick_ask_edit(&mut self, live: String) {
        let needs_answer = self.state.quick_ask.is_streaming
            || self.standalone_save.is_some()
            || self.standalone_save_failed;
        let quick_ask = &mut self.state.quick_ask;
        quick_ask.prompt = live;
        if !needs_answer && !quick_ask.was_asked(&quick_ask.prompt) {
            quick_ask.clear_answer();
        }
    }

    fn sync_live_input_values(&mut self, cx: &mut Context<Self>) {
        // Commands and removed attachments can empty the composer without a text change event.
        self.drop_draft_model_if_composer_empty(cx);
        let live_sidebar = self.sidebar_search_input.read(cx).value();
        if live_sidebar.as_ref() != self.state.sidebar_search_query.as_str() {
            let query = live_sidebar.to_string();
            self.state.set_sidebar_search_query(query);
        }
        if self.state.in_chat_find_open
            && let Some(find_input) = &self.in_chat_find_input
        {
            let live = find_input.read(cx).value().to_string();
            if live != self.state.in_chat_find_query {
                self.apply_in_chat_find_query_change(live, cx);
            }
        }
        if self.state.quick_ask_open
            && let Some(qa_input) = &self.quick_ask_input
        {
            let live = qa_input.read(cx).value().to_string();
            if live != self.state.quick_ask.prompt {
                self.apply_quick_ask_edit(live);
            }
        }
        if self.state.inspector_system_prompt_open {
            self.sync_system_prompt_from_editor(cx);
        }
        self.watch_composer_attachments(cx);
        // Sync slash menu visibility when composer value changes programmatically (e.g. tests)
        if self.state.mode == AppMode::Chat {
            self.composer_turn
                .sync(self.composer_input.read(cx).text(), &self.state);
            if self.state.slash_menu_open
                && !self.state.quick_ask_open
                && self
                    .state
                    .filtered_slash_menu_items(&self.composer_turn.draft)
                    .is_empty()
            {
                self.state.slash_menu_open = false;
                self.state.slash_menu_selected = 0;
            }
        }
    }

    fn move_sidebar_focus(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.state.move_sidebar_focus(forward);
        self.reveal_sidebar_focus(cx);
    }

    /// Scrolls the focused sidebar row into view. A row that is in full view does not move.
    fn reveal_sidebar_focus(&mut self, cx: &mut Context<Self>) {
        let row_count = self.state.sidebar_display_rows().len();
        self.sync_sidebar_list_state(row_count);
        if let Some(display_ix) = self.state.sidebar_focus_display_row() {
            let viewport = self.sidebar_list_state.viewport_bounds();
            match self.sidebar_list_state.bounds_for_item(display_ix) {
                Some(row) if row.top() >= viewport.top() && row.bottom() <= viewport.bottom() => {}
                Some(_) => self.sidebar_list_state.scroll_to_reveal_item(display_ix),
                None => self.sidebar_list_state.scroll_to(ListOffset {
                    item_ix: display_ix,
                    offset_in_item: px(0.),
                }),
            }
        }
        cx.notify();
    }

    /// Handles Left and Right on the focused sidebar row. Returns `false` if there was nothing to
    /// close, open or move to.
    fn step_sidebar_tree(&mut self, expand: bool, cx: &mut Context<Self>) -> bool {
        let before = self.state.visible_sidebar_focus();
        if matches!(before, Some(SidebarFocusTarget::Folder(_))) {
            // Before the folder toggles: that drops the measured row heights, and without them
            // the list would scroll the folder to its top even if it was in full view.
            self.reveal_sidebar_focus(cx);
        }
        if !self.state.step_sidebar_tree(expand) {
            return false;
        }
        if self.state.visible_sidebar_focus() == before {
            cx.notify();
        } else {
            self.reveal_sidebar_focus(cx);
        }
        true
    }

    /// Closes the action tray under a sidebar row and gives the focus back to the list. The
    /// focused tray button is no longer drawn, and without a drawn focus target no key would
    /// reach this view.
    pub(crate) fn close_sidebar_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.active_thread_menu_id = None;
        self.sidebar_list_focus.focus(window, cx);
    }

    /// Opens the focused conversation or toggles the focused folder. Returns `false` if the
    /// focused row is no longer listed, so that Enter never acts on another one.
    fn activate_sidebar_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let conv_id = match self.state.visible_sidebar_focus() {
            Some(SidebarFocusTarget::Conversation(id)) => id,
            Some(SidebarFocusTarget::Folder(id)) => {
                self.state.toggle_sidebar_folder(id);
                cx.notify();
                return true;
            }
            None => return false,
        };
        self.state.mode = AppMode::Chat;
        if self.state.active_tree.as_ref().map(|t| t.conversation().id) != Some(conv_id) {
            self.state.highlighted_message_id = None;
        }
        self.discard_dictation_when_leaving_chat(Some(conv_id));
        self.emit_navigation(AppCommand::SelectConversation {
            conversation_id: conv_id,
        });
        // A held key would send the draft that the composer shows.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        self.focus_composer(window, cx);
        cx.notify();
        true
    }

    /// Opens the action tray of the focused conversation and moves the focus into it.
    fn open_focused_sidebar_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(SidebarFocusTarget::Conversation(id)) = self.state.visible_sidebar_focus() else {
            return false;
        };
        self.state.active_thread_menu_id = Some(id);
        self.reveal_sidebar_focus(cx);
        self.sidebar_tray_focus.focus(window, cx);
        true
    }

    fn handle_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        if ApprovalKeyGuard::current(cx).press_is_swallowed() {
            // The keystroke interceptor stops this key, but GPUI still shows it to one listener.
            cx.stop_propagation();
            return;
        }
        let plain = !ks.modifiers.control
            && !ks.modifiers.platform
            && !ks.modifiers.alt
            && !ks.modifiers.shift;
        if self.state.recording_global_shortcut {
            if self.state.mode != AppMode::Settings
                || self.state.settings_tab != SettingsTab::Keybindings
            {
                self.state.recording_global_shortcut = false;
            } else {
                let key = ks.key.as_str();
                if plain && key == "escape" {
                    self.state.recording_global_shortcut = false;
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if matches!(
                    key,
                    "control" | "alt" | "shift" | "platform" | "super" | "meta"
                ) {
                    cx.stop_propagation();
                    return;
                }
                if let Some(problem) = unrecordable_key(ks, window.modifiers()) {
                    self.state.recording_global_shortcut = false;
                    self.state.global_shortcut_conflict = Some(problem);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                let mut parts: Vec<String> = Vec::with_capacity(5);
                if ks.modifiers.control {
                    parts.push("Ctrl".to_owned());
                }
                if ks.modifiers.alt {
                    parts.push("Alt".to_owned());
                }
                if ks.modifiers.shift {
                    parts.push("Shift".to_owned());
                }
                if ks.modifiers.platform {
                    parts.push("Super".to_owned());
                }
                parts.push(key.to_owned());
                let raw = parts.join("+");
                self.apply_global_shortcut_rebind(&raw, cx);
                cx.stop_propagation();
                return;
            }
        }
        let key = ks.key.as_str();
        // The usual shortcut for a context menu, next to the Menu key.
        let shift_f10 = key == "f10"
            && ks.modifiers.shift
            && !ks.modifiers.control
            && !ks.modifiers.platform
            && !ks.modifiers.alt;
        if !plain && !shift_f10 {
            return;
        }

        if self.state.pending_delete.is_some() {
            if key == "escape" {
                self.cancel_pending_delete(window, cx);
                cx.stop_propagation();
            }
            return;
        }

        if self.is_folder_editor_on_top() {
            if key == "escape" {
                self.dismiss_folder_editor(window, cx);
                cx.stop_propagation();
            }
            return;
        }

        if self.state.keyboard_cheatsheet_open {
            if key == "escape" {
                self.close_keyboard_cheatsheet(window, cx);
                cx.stop_propagation();
            }
            return;
        }

        if self.state.notification_history_open {
            self.handle_notification_history_key(key, window, cx);
            return;
        }

        if self.state.model_picker_target.is_some() {
            match key {
                "down" => {
                    self.move_model_picker_selection(1, cx);
                    cx.stop_propagation();
                }
                "up" => {
                    self.move_model_picker_selection(-1, cx);
                    cx.stop_propagation();
                }
                "enter" => {
                    self.apply_selected_model_picker_option(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                }
                "escape" => {
                    self.close_model_picker(window, cx);
                    self.restore_dialog_overlay_origin(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }
                _ => {}
            }
            return;
        }

        if self.state.command_palette_open {
            match key {
                "down" => {
                    self.state.command_palette_no_match_feedback = false;
                    self.move_palette_selection(1, cx);
                    cx.stop_propagation();
                }
                "up" => {
                    self.state.command_palette_no_match_feedback = false;
                    self.move_palette_selection(-1, cx);
                    cx.stop_propagation();
                }
                "enter" => {
                    self.execute_selected_palette_entry(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                }
                "escape" => {
                    self.close_command_palette(window, cx);
                    self.restore_dialog_overlay_origin(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }
                _ if (matches!(key, "backspace" | "delete") || ks.key_char.is_some())
                    && self.state.command_palette_no_match_feedback =>
                {
                    self.state.command_palette_no_match_feedback = false;
                    cx.notify();
                }
                _ => {}
            }
            return;
        }

        if self.state.global_search_open {
            match key {
                "down" => {
                    self.move_global_search_selection(1, cx);
                    cx.stop_propagation();
                }
                "up" => {
                    self.move_global_search_selection(-1, cx);
                    cx.stop_propagation();
                }
                // Enter on a focused filter pill activates that pill, not the selected hit.
                "enter" if !self.is_global_search_filter_focused(window, cx) => {
                    if !self.state.filtered_search_hits().is_empty() {
                        self.open_selected_global_search_hit(window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }
                "escape" => {
                    self.state.global_search_open = false;
                    self.restore_dialog_overlay_origin(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }
                _ => {}
            }
            return;
        }

        // The standalone window always shows the card, even after "Open in Arena" clears
        // `quick_ask_open`.
        if self.state.quick_ask_open || self.state.standalone_quick_ask {
            match key {
                "enter"
                    if self
                        .quick_ask_input
                        .as_ref()
                        .is_some_and(|i| i.read(cx).focus_handle(cx).is_focused(window)) =>
                {
                    self.submit_quick_ask(window, cx);
                    cx.stop_propagation();
                }
                "escape" => {
                    if self.dismiss_quick_ask_transient(window, cx) {
                        window.prevent_default();
                    } else {
                        self.dismiss_quick_ask(window, cx);
                    }
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }

        if self.state.in_chat_find_open && key == "escape" {
            self.close_in_chat_find(window, cx);
            cx.stop_propagation();
            return;
        }

        if self.state.mode == AppMode::Chat && key == "escape" {
            if self.state.active_thread_menu_id.is_some()
                || self.state.creating_folder
                || self.state.renaming_folder_id.is_some()
                || self.state.renaming_conversation_id.is_some()
            {
                let was_creating_folder = self.state.creating_folder;
                self.state.active_thread_menu_id = None;
                self.state.creating_folder = false;
                self.state.renaming_folder_id = None;
                self.state.renaming_conversation_id = None;
                if was_creating_folder {
                    self.state.bump_sidebar_generation();
                }
                self.sidebar_list_focus.focus(window, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if self.state.editing_message_id.is_some() && !self.state.slash_menu_open {
                self.cancel_edit_and_branch(window, cx);
                cx.stop_propagation();
                return;
            }
        }

        if self.state.mode == AppMode::Chat && !self.state.sidebar_collapsed {
            let sidebar_inline_input_focused =
                self.rename_input.as_ref().is_some_and(|input| {
                    input.read(cx).focus_handle(cx).contains_focused(window, cx)
                }) || self.new_folder_input.as_ref().is_some_and(|input| {
                    input.read(cx).focus_handle(cx).contains_focused(window, cx)
                });
            // Keys that also edit text act on the focused row only while no input has the focus.
            let sidebar_rows_active =
                self.focus_handle.is_focused(window) || self.sidebar_list_focus.is_focused(window);
            let sidebar_list_active = sidebar_rows_active
                || self
                    .sidebar_search_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window);
            let sidebar_any_focused = !sidebar_inline_input_focused
                && (sidebar_list_active || self.sidebar_list_focus.contains_focused(window, cx));
            if sidebar_any_focused {
                match key {
                    "down" => {
                        if !sidebar_list_active {
                            self.sidebar_list_focus.focus(window, cx);
                        }
                        self.move_sidebar_focus(true, cx);
                        cx.stop_propagation();
                    }
                    "up" => {
                        if !sidebar_list_active {
                            self.sidebar_list_focus.focus(window, cx);
                        }
                        self.move_sidebar_focus(false, cx);
                        cx.stop_propagation();
                    }
                    // Not while it is held, or a folder would open and close with every repeat.
                    "enter"
                        if sidebar_list_active
                            && !event.is_held
                            && self.activate_sidebar_focus(window, cx) =>
                    {
                        cx.stop_propagation();
                    }
                    "left" | "right"
                        if sidebar_rows_active && self.step_sidebar_tree(key == "right", cx) =>
                    {
                        cx.stop_propagation();
                    }
                    "f2" if sidebar_rows_active => {
                        if let Some(target) = self.state.visible_sidebar_focus() {
                            // The list draws only visible rows, and the input has to be drawn to
                            // receive keys.
                            self.reveal_sidebar_focus(cx);
                            self.begin_sidebar_rename(target, window, cx);
                            cx.stop_propagation();
                        }
                    }
                    "menu" | "f10"
                        if (key == "menu" || shift_f10)
                            && sidebar_rows_active
                            && self.open_focused_sidebar_tray(window, cx) =>
                    {
                        cx.stop_propagation();
                    }
                    "delete" | "backspace" if sidebar_rows_active && !event.is_held => {
                        if let Some(SidebarFocusTarget::Conversation(id)) =
                            self.state.visible_sidebar_focus()
                        {
                            self.reveal_sidebar_focus(cx);
                            self.request_delete_conversation(id, window, cx);
                            cx.stop_propagation();
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    pub(crate) fn cancel_edit_and_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(draft) = self.state.end_message_edit() {
            self.replace_composer_text(draft, window, cx);
        }
    }

    /// Loads `message_id` into the composer for Edit & Branch, setting any unsent draft aside.
    pub(crate) fn start_edit_and_branch(
        &mut self,
        message_id: MessageId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_text = self.composer_input.read(cx).value();
        if let Some(content) = self.state.begin_message_edit(message_id, &current_text) {
            self.replace_composer_text(content, window, cx);
            self.composer_input.update(cx, |s, cx| s.focus(window, cx));
        }
    }

    /// Shows `text` in the composer after its draft was swapped, with the caret at the end so that
    /// typing continues it. Focus does not move, because background events also swap drafts.
    pub(crate) fn replace_composer_text(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Ok(mut cache) = self.composer_attachment_preview_cache.try_borrow_mut() {
            cache.clear();
        }
        self.composer_input.update(cx, |s, cx| {
            let end = text.len();
            s.set_value(text, window, cx);
            // `set_value` leaves a multi-line caret at 0; `set_cursor_position` would take focus.
            s.set_selected_range(end..end, cx);
        });
        cx.notify();
    }

    /// Returns a handle to the chat transcript's [`MessageScrollerState`].
    #[must_use]
    pub fn scroller(&self) -> &Entity<MessageScrollerState> {
        &self.scroller
    }

    /// Returns the tracked [`ScrollHandle`] for an Arena comparison column (`0..4`).
    #[must_use]
    pub fn arena_scroll_handle(&self, column_index: usize) -> Option<&ScrollHandle> {
        self.arena_scroll_handles.get(column_index)
    }

    /// Returns the tracked horizontal [`ScrollHandle`] for the Arena column track.
    #[must_use]
    pub fn arena_track_scroll_handle(&self) -> &ScrollHandle {
        &self.arena_track_scroll_handle
    }

    /// Scrolls the horizontal Arena column track so `column_index` sits cleanly inside the viewport.
    pub fn scroll_arena_column_into_view(
        &self,
        column_index: usize,
        col_width: f32,
        available_width: f32,
        col_count: usize,
    ) {
        let target_x = crate::views::arena::arena_column_scroll_target_x(
            column_index,
            col_width,
            available_width,
            col_count,
            f32::from(self.arena_track_scroll_handle.max_offset().x),
        );
        self.arena_track_scroll_handle
            .set_offset(point(px(-target_x), px(0.)));
    }

    /// Returns the masked API-key [`InputState`] entity for the first provider matching `kind`.
    #[must_use]
    pub fn provider_key_input(&self, kind: ProviderKind) -> Option<&Entity<InputState>> {
        let pid = self.state.providers.iter().find(|c| c.kind == kind)?.id;
        self.provider_key_inputs.get(&pid)
    }

    /// Returns the Base URL [`InputState`] entity for the first provider matching `kind`.
    #[must_use]
    pub fn provider_url_input(&self, kind: ProviderKind) -> Option<&Entity<InputState>> {
        let pid = self.state.providers.iter().find(|c| c.kind == kind)?.id;
        self.provider_url_inputs.get(&pid)
    }

    /// Returns the masked API-key [`InputState`] entity for a specific [`ProviderId`].
    #[must_use]
    pub fn provider_key_input_by_id(&self, id: ProviderId) -> Option<&Entity<InputState>> {
        self.provider_key_inputs.get(&id)
    }

    /// Returns the Base URL [`InputState`] entity for a specific [`ProviderId`].
    #[must_use]
    pub fn provider_url_input_by_id(&self, id: ProviderId) -> Option<&Entity<InputState>> {
        self.provider_url_inputs.get(&id)
    }

    /// Returns the input and output price [`InputState`] entities for a specific [`ProviderId`].
    #[must_use]
    pub fn provider_price_inputs_by_id(&self, id: ProviderId) -> Option<&[Entity<InputState>; 2]> {
        self.provider_price_inputs.get(&id)
    }

    /// Returns the Sidebar filter [`InputState`] entity.
    #[must_use]
    pub fn sidebar_search_input(&self) -> &Entity<InputState> {
        &self.sidebar_search_input
    }

    /// Returns the virtualized sidebar [`ListState`].
    #[must_use]
    pub fn sidebar_list_state(&self) -> &ListState {
        &self.sidebar_list_state
    }

    /// Returns the virtualized Artifact Pane code-view [`UniformListScrollHandle`].
    #[must_use]
    pub fn artifact_code_scroll_handle(&self) -> &UniformListScrollHandle {
        &self.artifact_code_scroll_handle
    }

    /// Returns the Artifact Pane [`ListState`] for text and Markdown sources, whose lines wrap.
    #[must_use]
    pub fn artifact_text_list_state(&self) -> &ListState {
        &self.artifact_text_list_state
    }

    /// Returns the Sidebar `+ Folder` [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn new_folder_input(&self) -> &Entity<InputState> {
        self.new_folder_input
            .as_ref()
            .expect("new_folder_input is initialized when creating a sidebar folder")
    }

    /// Returns the Sidebar inline rename [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn rename_input(&self) -> &Entity<InputState> {
        self.rename_input
            .as_ref()
            .expect("rename_input is initialized when renaming a folder or conversation")
    }

    /// Returns the inline rating note input state entity.
    #[must_use]
    pub fn rating_note_input(&self) -> &Entity<InputState> {
        &self.rating_note_input
    }

    /// Returns the Knowledge Base add-folder [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn knowledge_folder_input(&self) -> &Entity<InputState> {
        self.knowledge_folder_input
            .as_ref()
            .expect("knowledge_folder_input is initialized when Settings → Data is opened")
    }

    /// Returns the Universal Auto-Import path [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn import_path_input(&self) -> &Entity<InputState> {
        self.import_path_input
            .as_ref()
            .expect("import_path_input is initialized when Settings → Data is opened")
    }

    /// Returns the sync folder path [`InputState`] entity.
    #[must_use]
    pub fn sync_folder_input(&self) -> &Entity<InputState> {
        self.sync_folder_input
            .as_ref()
            .expect("sync_folder_input is initialized when Settings → Data is opened")
    }

    /// Returns the masked sync passphrase [`InputState`] entity.
    #[must_use]
    pub fn sync_passphrase_input(&self) -> &Entity<InputState> {
        self.sync_passphrase_input
            .as_ref()
            .expect("sync_passphrase_input is initialized when Settings → Data is opened")
    }

    /// Returns the External IDE/App Config path [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn external_config_path_input(&self) -> &Entity<InputState> {
        self.external_config_path_input.as_ref().expect(
            "external_config_path_input is initialized when Settings → Data or MCP is opened",
        )
    }

    /// Returns the custom export path [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn export_path_input(&self) -> &Entity<InputState> {
        self.export_path_input
            .as_ref()
            .expect("export_path_input is initialized when Settings → Data is opened")
    }

    /// Returns the monthly USD budget [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn monthly_budget_input(&self) -> &Entity<InputState> {
        self.monthly_budget_input
            .as_ref()
            .expect("monthly_budget_input is initialized when Settings → Usage & Cost is opened")
    }

    /// Returns the custom preset name [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn new_preset_name_input(&self) -> &Entity<InputState> {
        &self
            .preset_editor_inputs
            .as_ref()
            .expect("preset_editor_inputs are initialized when Settings → Presets is opened")
            .name
    }

    /// Returns the custom preset prompt [`TextareaState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn new_preset_prompt_input(&self) -> &Entity<TextareaState> {
        &self
            .preset_editor_inputs
            .as_ref()
            .expect("preset_editor_inputs are initialized when Settings → Presets is opened")
            .prompt
    }

    /// Returns the web search API key [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn web_search_key_input(&self) -> &Entity<InputState> {
        self.web_search_key_input
            .as_ref()
            .expect("web_search_key_input is initialized when Settings opens on its tab")
    }

    /// Returns the SearXNG URL input state entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn web_search_url_input(&self) -> &Entity<InputState> {
        self.web_search_url_input
            .as_ref()
            .expect("web_search_url_input is initialized when Settings opens on its tab")
    }

    /// Returns the new MCP server name [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn new_mcp_name_input(&self) -> &Entity<InputState> {
        &self
            .mcp_editor_inputs
            .as_ref()
            .expect("mcp_editor_inputs are initialized when Settings → MCP Servers is opened")
            .name
    }

    /// Returns the new MCP server command/URL [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn new_mcp_cmd_input(&self) -> &Entity<InputState> {
        &self
            .mcp_editor_inputs
            .as_ref()
            .expect("mcp_editor_inputs are initialized when Settings → MCP Servers is opened")
            .cmd
    }

    /// Returns the MCP server stdio arguments [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn new_mcp_args_input(&self) -> &Entity<InputState> {
        &self
            .mcp_editor_inputs
            .as_ref()
            .expect("mcp_editor_inputs are initialized when Settings → MCP Servers is opened")
            .args
    }

    /// OAuth client ID input in the MCP server form.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn new_mcp_client_id_input(&self) -> &Entity<InputState> {
        &self
            .mcp_editor_inputs
            .as_ref()
            .expect("mcp_editor_inputs are initialized when Settings → MCP Servers is opened")
            .client_id
    }

    /// Returns the MCP server tool timeout [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn new_mcp_timeout_input(&self) -> &Entity<InputState> {
        &self
            .mcp_editor_inputs
            .as_ref()
            .expect("mcp_editor_inputs are initialized when Settings → MCP Servers is opened")
            .timeout
    }

    /// Returns the number of secret key/value rows in the MCP add/edit form.
    #[must_use]
    pub fn mcp_secret_row_count(&self) -> usize {
        self.mcp_secret_rows.len()
    }

    /// Returns the key [`InputState`] entity for the MCP secret row at `idx`.
    #[must_use]
    pub fn mcp_secret_key_input(&self, idx: usize) -> Option<&Entity<InputState>> {
        self.mcp_secret_rows.get(idx).map(|r| &r.key_input)
    }

    /// Returns the masked value [`InputState`] entity for the MCP secret row at `idx`.
    #[must_use]
    pub fn mcp_secret_value_input(&self, idx: usize) -> Option<&Entity<InputState>> {
        self.mcp_secret_rows.get(idx).map(|r| &r.value_input)
    }

    /// Returns the currently selected transport mode in the MCP add/edit form.
    #[must_use]
    pub fn mcp_form_transport(&self) -> McpFormTransport {
        self.mcp_form_transport
    }

    /// Returns the ID of the MCP server currently loaded for editing, if any.
    #[must_use]
    pub fn editing_mcp_server_id(&self) -> Option<&str> {
        self.editing_mcp_server_id.as_deref()
    }

    /// Returns the Inspector temperature [`SliderState`] entity.
    #[must_use]
    pub fn temp_slider(&self) -> &Entity<SliderState> {
        &self.temp_slider
    }

    /// Returns the Inspector top-p [`SliderState`] entity.
    #[must_use]
    pub fn top_p_slider(&self) -> &Entity<SliderState> {
        &self.top_p_slider
    }

    /// Returns the Inspector max-tokens [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn max_tokens_input(&self) -> &Entity<InputState> {
        self.max_tokens_input
            .as_ref()
            .expect("max_tokens_input is initialized when the Inspector is opened")
    }

    /// Returns the Inspector inline system prompt [`TextareaState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn inspector_system_prompt_input(&self) -> &Entity<TextareaState> {
        self.inspector_system_prompt_input
            .as_ref()
            .expect("inspector_system_prompt_input is initialized when the Inspector system prompt editor is opened")
    }

    /// Returns the Settings -> Prompts command slug [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn prompt_cmd_input(&self) -> &Entity<InputState> {
        &self
            .prompt_editor_inputs
            .as_ref()
            .expect("prompt_editor_inputs are initialized when Settings → Prompts is opened")
            .cmd
    }

    /// Returns the Settings -> Prompts title [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn prompt_title_input(&self) -> &Entity<InputState> {
        &self
            .prompt_editor_inputs
            .as_ref()
            .expect("prompt_editor_inputs are initialized when Settings → Prompts is opened")
            .title
    }

    /// Returns the Settings -> Prompts template body [`TextareaState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn prompt_body_input(&self) -> &Entity<TextareaState> {
        &self
            .prompt_editor_inputs
            .as_ref()
            .expect("prompt_editor_inputs are initialized when Settings → Prompts is opened")
            .body
    }

    /// Returns the Settings -> Prompts JSON import/export [`TextareaState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn prompt_json_io_input(&self) -> &Entity<TextareaState> {
        &self
            .prompt_editor_inputs
            .as_ref()
            .expect("prompt_editor_inputs are initialized when Settings → Prompts is opened")
            .json_io
    }

    /// Returns the ID of the prompt template currently being edited in Settings -> Prompts, if any.
    #[must_use]
    pub fn editing_prompt_id(&self) -> Option<&str> {
        self.editing_prompt_id.as_deref()
    }

    /// Returns the Settings -> Presets temperature [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn new_preset_temp_input(&self) -> &Entity<InputState> {
        &self
            .preset_editor_inputs
            .as_ref()
            .expect("preset_editor_inputs are initialized when Settings → Presets is opened")
            .temp
    }

    /// Returns the active Composer inline template variable [`TextareaState`] entities, if open.
    #[must_use]
    pub fn active_prompt_var_inputs(&self) -> Vec<Entity<TextareaState>> {
        self.active_prompt_vars
            .as_ref()
            .map(|active| active.inputs.clone())
            .unwrap_or_default()
    }

    /// Returns the Arena composer [`TextareaState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn arena_composer_input(&self) -> &Entity<TextareaState> {
        self.arena_composer_input
            .as_ref()
            .expect("arena_composer_input is initialized when Arena mode is opened")
    }

    /// Returns the Zed theme JSON [`TextareaState`] entity in Settings -> Appearance.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn zed_theme_input(&self) -> &Entity<TextareaState> {
        self.zed_theme_input
            .as_ref()
            .expect("zed_theme_input is initialized when Settings → Appearance is opened")
    }

    /// Returns the main chat composer [`TextareaState`] entity.
    #[must_use]
    pub fn composer_input(&self) -> &Entity<TextareaState> {
        &self.composer_input
    }

    /// Returns the Quick Ask [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn quick_ask_input(&self) -> &Entity<InputState> {
        self.quick_ask_input
            .as_ref()
            .expect("quick_ask_input is initialized when Quick Ask is opened")
    }

    /// Returns the Command Palette [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn palette_input(&self) -> &Entity<InputState> {
        self.palette_input
            .as_ref()
            .expect("palette_input is initialized when the Command Palette is opened")
    }

    /// Returns the Model Picker search [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn model_picker_input(&self) -> &Entity<InputState> {
        self.model_picker_input
            .as_ref()
            .expect("model_picker_input is initialized when the Model Picker is opened")
    }

    /// Returns the In-Chat Find [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn in_chat_find_input(&self) -> &Entity<InputState> {
        self.in_chat_find_input
            .as_ref()
            .expect("in_chat_find_input is initialized when In-Chat Find is opened")
    }

    /// Returns the Global Search [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn global_search_input(&self) -> &Entity<InputState> {
        self.global_search_input
            .as_ref()
            .expect("global_search_input is initialized when Global Search is opened")
    }

    /// Returns a read-only reference to the current [`ShaleUiState`].
    #[must_use]
    pub fn state(&self) -> &ShaleUiState {
        &self.state
    }

    /// Returns a mutable reference to the current [`ShaleUiState`].
    pub fn state_mut(&mut self) -> &mut ShaleUiState {
        self.palette_model_rows.take();
        &mut self.state
    }

    pub(crate) fn emit_command(&mut self, command: AppCommand) {
        // Keep the awaited conversation in step with the engine, which drops this
        // window's pending load on the same commands. A leftover pending id would let
        // another window's later load of that conversation switch this window to it.
        if command.supersedes_selection() {
            self.state.initial_conversation_id = None;
            self.state.pending_conversation_id = match &command {
                AppCommand::SelectConversation { conversation_id }
                | AppCommand::RevealMessage {
                    conversation_id, ..
                } => Some(*conversation_id),
                // A standalone Quick Ask window never shows the promoted thread itself.
                AppCommand::PromoteQuickAsk {
                    conversation_id, ..
                } if !self.state.standalone_quick_ask => *conversation_id,
                _ => None,
            };
        }
        (self.on_command)(command);
    }

    /// Emits a command by which the user moves to another conversation or branch.
    ///
    /// Forgets the target of an earlier search jump first. Its reload may never arrive, and a
    /// leftover target would make the next `ConversationLoaded` switch back to the hit's branch.
    pub(crate) fn emit_navigation(&mut self, command: AppCommand) {
        self.state.pending_scroll_message_id = None;
        self.emit_command(command);
    }

    pub(crate) fn create_new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.create_new_chat_in(None, window, cx);
    }

    /// Starts a chat in `folder_id`, where the folder's preset applies if it has one.
    pub(crate) fn create_new_chat_in(
        &mut self,
        folder_id: Option<FolderId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_quick_ask_state(cx);
        self.discard_dictation_when_leaving_chat(None);
        self.show_blank_chat(window, cx);
        // First messages already queued in `pending_sends` keep waiting for their own creates.
        let request_id = self.state.begin_create_conversation();
        self.state.folder_ui.new_chat_folder = folder_id;
        let preset_id = self.state.preset_for_new_chat(folder_id);
        self.emit_navigation(AppCommand::CreateConversation {
            title: None,
            folder_id,
            preset_id,
            request_id: Some(request_id),
        });
        self.composer_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Switches the window to an empty chat with no conversation behind it yet.
    fn show_blank_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.mode = AppMode::Chat;
        self.bind_edited_conversation();
        self.state.active_tree = None;
        // New chats start from the workspace default, not from the chat being left.
        self.state.restore_workspace_selection();
        self.sync_model_param_widgets(window, cx);
        self.state.invalidate_active_path_cache();
        self.cancel_edit_and_branch(window, cx);
        self.leave_chat_draft(window, cx);
        self.state.highlighted_message_id = None;
        self.state.draft_knowledge_overrides.clear();
        self.scroller.update(cx, |s, cx| s.reset(0, cx));
    }

    /// Whether the composer holds nothing the user could lose: no text, attachments,
    /// half-filled prompt template, or message edit (which has the unsent draft set aside).
    fn composer_is_empty(&self, cx: &App) -> bool {
        self.active_prompt_vars.is_none()
            && self.state.editing_message_id.is_none()
            && self.state.composer_attachments.is_empty()
            && self.state.pending_url_fetches.is_empty()
            && self.state.pending_image_conversions.is_empty()
            && self.state.pending_mcp_requests.is_empty()
            && self.composer_input.read(cx).value().trim().is_empty()
    }

    /// Forgets the model of a restored draft once the user has removed that draft, so that it
    /// cannot apply to whatever is written next.
    fn drop_draft_model_if_composer_empty(&mut self, cx: &App) {
        if self.state.composer_draft_model.is_some()
            && self.state.composer_attachments.is_empty()
            && self.composer_input.read(cx).value().trim().is_empty()
        {
            self.state.composer_draft_model = None;
        }
    }

    /// Moves a failed first message into the composer, which the caller has checked is empty,
    /// together with the model it was written for. A Quick Ask prompt may use another model than
    /// the chat, and must not go to that chat's provider when it is sent again. The window's own
    /// model stays as it is, because later messages must not follow this one.
    fn move_failed_send_to_composer(
        &mut self,
        request_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(failed) = self.state.take_failed_send(request_id) else {
            return;
        };
        self.state.composer_draft_model = Some(ModelSelection {
            provider_id: failed.provider_id,
            provider: failed.provider,
            model_id: failed.model_id,
        });
        self.state.composer_attachments = failed.attachments;
        if self.state.draft_knowledge_overrides.is_empty() {
            self.state.draft_knowledge_overrides = failed.knowledge_overrides;
        }
        self.replace_composer_text(failed.content, window, cx);
        self.schedule_composer_draft_save(cx);
    }

    /// Reopens a failed first message as an unsent draft in a blank chat, so sending it again
    /// creates a new conversation instead of posting into the one on screen.
    pub(crate) fn restore_failed_send(
        &mut self,
        request_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.composer_is_empty(cx) {
            self.state.push_notification(
                NotificationLevel::Info,
                "Composer Not Empty",
                if self.state.editing_message_id.is_some() {
                    "Send or cancel the message edit before restoring this message."
                } else {
                    "Send or clear the current draft before restoring this message."
                },
            );
            self.ensure_toast_timer(cx);
            cx.notify();
            return;
        }
        self.show_blank_chat(window, cx);
        self.state.artifact_pane.reset_for_conversation_change();
        self.state.pending_conversation_id = None;
        self.state.pending_create_request_id = None;
        self.move_failed_send_to_composer(request_id, window, cx);
        self.composer_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Drops a failed first message the user no longer wants.
    pub(crate) fn discard_failed_send(&mut self, request_id: u64, cx: &mut Context<Self>) {
        let _ = self.state.take_failed_send(request_id);
        cx.notify();
    }

    pub(crate) fn submit_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_composer_inner(false, window, cx);
    }

    /// Confirms the composer banner: replays the held command, or sends the draft.
    pub(crate) fn confirm_over_budget_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.pending_paid_command.is_some() {
            self.confirm_paid_command(window, cx);
        } else if std::mem::take(&mut self.state.pending_over_budget_confirm) {
            self.submit_composer_inner(true, window, cx);
        }
    }

    /// Replays the held command, unless what it was built from changed since it was held.
    pub(crate) fn confirm_paid_command(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.state.drop_stale_over_budget_confirms();
        // The preset may have been deleted while the command waited.
        if self.state.pending_paid_command.is_some() && self.refuse_missing_preset(cx) {
            self.state.pending_paid_command = None;
            return;
        }
        if let Some(pending) = self.state.pending_paid_command.take() {
            self.dispatch_paid_command(pending.command, cx);
        }
        cx.notify();
    }

    /// Emits a command that calls a model on the open conversation, or holds it
    /// behind the over-budget banner until the user confirms.
    pub(crate) fn request_paid_command(
        &mut self,
        action: PaidAction,
        conversation_id: ConversationId,
        command: AppCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.command_requires_over_budget_confirm(&command) {
            self.state.pending_paid_command = None;
            self.dispatch_paid_command(command, cx);
            return;
        }
        // Shortcuts and the command palette also work outside Chat, where the composer
        // (and so its banner) is not visible. An open Quick Ask card shows the banner itself:
        // changing the mode would close the card and stop an answer that is still streaming.
        if self.state.mode != AppMode::Chat && !self.state.quick_ask_open {
            self.set_mode(AppMode::Chat, window, cx);
        }
        self.state.context_budget_popover_open = false;
        self.state
            .hold_paid_command(action, conversation_id, command);
        cx.notify();
    }

    fn dispatch_paid_command(&mut self, command: AppCommand, cx: &mut Context<Self>) {
        // Compaction progress starts only when the command is really sent, never while held.
        if let AppCommand::CompactBranch {
            conversation_id, ..
        } = &command
        {
            self.state.begin_compaction(*conversation_id);
            self.state.context_budget_popover_open = false;
        }
        if matches!(command, AppCommand::Regenerate { .. }) {
            self.emit_navigation(command);
        } else {
            self.emit_command(command);
        }
        cx.notify();
    }

    /// Drops the staged images the active text-only model cannot read, then sends the rest.
    /// With nothing else to send, only the images are removed.
    pub(crate) fn send_without_unsupported_images(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.pending_text_only_images_confirm = false;
        self.state
            .composer_attachments
            .retain(|a| !a.has_image_data());
        self.state.preview_attachment_id = None;
        self.submit_composer_inner(false, window, cx);
        cx.notify();
    }

    fn submit_composer_inner(
        &mut self,
        bypass_budget_confirm: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.pending_image_conversions.is_empty() {
            self.state.push_notification(
                NotificationLevel::Info,
                "Image Still Processing",
                "The pasted image is being converted. Send again once it is attached.",
            );
            cx.notify();
            return;
        }
        let mut content = self.composer_input.read(cx).value().trim().to_owned();
        if content.is_empty() {
            if self.state.composer_attachments.is_empty() {
                return;
            }
            // The attachments belong to the prompt that is still being filled in.
            if let Some(active) = &self.active_prompt_vars {
                let command = active.source.label();
                self.state.push_notification(
                    NotificationLevel::Warning,
                    "Message not sent",
                    format!("Insert or cancel {command} before you send the attachments."),
                );
                cx.notify();
                return;
            }
        }
        if self.refuse_missing_preset(cx) {
            return;
        }
        // An edit of a message that is about to go would fail after the composer was cleared, so
        // stop before that. An ordinary message waits behind the deletion in the engine.
        if self.state.editing_message_id.is_some() && self.state.hold_send_during_deletion() {
            self.ensure_toast_timer(cx);
            cx.notify();
            return;
        }
        // Before the budget check, which must not ask about a line that only opens the strip.
        let used_template = match self.resolve_slash_submission(&content, window, cx) {
            SlashSubmission::AsTyped => None,
            SlashSubmission::Expanded { command, text } => {
                content = text;
                Some(command)
            }
            SlashSubmission::Handled => return,
        };
        // The draft supersedes any held Regenerate / Continue / compaction / retitle command.
        self.state.pending_paid_command = None;
        let mut model = self.state.composer_model();
        // `/image <description>` sends one prompt to an image model and leaves the
        // selected chat model as it is.
        let image_prompt = shale_core::parse_slash_invocation(&content)
            .filter(|(command, _)| command == "/image")
            .map(|(_, prompt)| prompt.to_owned());
        // Checked before the budget so that confirming the budget cannot skip it.
        // `/image` goes to another model, which refuses an image itself if it takes none.
        if image_prompt.is_none() && self.state.staged_images_unsupported() {
            self.state.pending_text_only_images_confirm = true;
            cx.notify();
            return;
        }
        self.state.pending_text_only_images_confirm = false;
        let makes_image = self.state.draft_makes_image(&content);
        // The number that the composer shows for this picture. An unknown price adds nothing.
        let image_cost = makes_image
            .then(|| self.state.draft_cost_usd(&content, 0))
            .flatten()
            .unwrap_or(0.0);
        if let Some(prompt) = image_prompt {
            if prompt.is_empty() {
                self.state.push_notification(
                    NotificationLevel::Info,
                    "Describe the Image",
                    "Type what to draw after /image, for example: /image a paper boat at sunset",
                );
                cx.notify();
                return;
            }
            let Some(image_target) = self.state.composer_image_target() else {
                if self.state.stays_on_this_computer() {
                    self.state.notify_no_local_image_model();
                } else {
                    self.state.push_notification(
                        NotificationLevel::Warning,
                        "No Image Model",
                        "Add a key for a provider with image models in Settings → Providers, then refresh its models.",
                    );
                }
                cx.notify();
                return;
            };
            content = prompt;
            (model.provider_id, model.provider, model.model_id) = image_target;
        }
        let is_one_off = model != self.state.window_model();
        // A first message creates the chat, which can get a preset from its folder.
        let folder_id = self.state.folder_ui.new_chat_folder;
        let new_chat = match self.state.selection_of_new_chat(folder_id) {
            _ if self.state.active_tree.is_some() => None,
            Ok(selection) => Some(selection),
            Err(reason) => {
                self.state.push_notification(
                    NotificationLevel::Warning,
                    "Message Not Sent",
                    reason,
                );
                cx.notify();
                return;
            }
        };
        let from_folder = new_chat
            .as_ref()
            .filter(|chat| **chat != self.state.active_selection());
        // Checked before the budget, or the user would confirm it for a message that is refused.
        let provider_id = if let Some(chat) = from_folder {
            // A picture, or a draft written for another model, keeps the model it names.
            if !is_one_off {
                model.provider_id = chat.provider_id;
                model.provider = chat.provider;
                model.model_id.clone_from(&chat.model_id);
            }
            let card = self.state.card_for_request(
                model.provider_id,
                model.provider,
                &model.model_id,
                chat.params.local_only,
            );
            card.map_err(|err| self.ask_for_provider(format!("{}: {err}", model.model_id), cx))
                .ok()
        } else {
            self.request_provider_for(&model, cx).ok()
        };
        let Some(provider_id) = provider_id else {
            return;
        };
        model.provider_id = provider_id;
        let may_cost_money =
            !self
                .state
                .is_free_request(model.provider_id, model.provider, &model.model_id);
        if !bypass_budget_confirm
            && self
                .state
                .requires_over_budget_confirm_for(may_cost_money, image_cost)
        {
            self.state.held_draft_cost_usd = image_cost;
            self.state.pending_over_budget_confirm = true;
            cx.notify();
            return;
        }
        self.state.pending_over_budget_confirm = false;
        if let Some(command) = self.state.bind_conversation_for_turn() {
            self.emit_command(command);
        }
        if self.state.take_unsaved_stand_in() {
            self.persist_preferences();
        }
        if let Some(command) = used_template {
            self.record_prompt_use(command);
        }
        self.plain_text_draft = None;
        self.state.slash_menu_open = false;
        self.state.mention_menu_open = false;
        self.state.mention_trigger = None;
        self.state.mention_selected = 0;
        self.state.preview_attachment_id = None;
        self.state.context_budget_popover_open = false;
        if let Ok(mut cache) = self.composer_attachment_preview_cache.try_borrow_mut() {
            cache.clear();
        }
        let attachments = std::mem::take(&mut self.state.composer_attachments);
        self.state.composer_draft_model = None;
        self.replace_composer_text_undoably(String::new(), window, cx);
        self.focus_composer(window, cx);
        self.composer_had_draft_since_modifier_change = true;

        let use_knowledge = self.state.uses_knowledge();

        // The edit is consumed by this send, so hand the composer back to the draft it replaced.
        let editing_target = self.state.editing_message_id;
        self.cancel_edit_and_branch(window, cx);
        // Holding the key must not send that draft as well.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);

        if let Some(target_id) = editing_target
            && let Some(conv_id) = self.state.active_tree.as_mut().map(|tree| {
                let conv_id = tree.conversation().id;
                let _ = tree.edit_and_branch(target_id, content.clone(), attachments.clone());
                conv_id
            })
        {
            self.state.rebuild_active_path_cache();
            let count = self.state.active_message_count();
            self.scroller.update(cx, |s, cx| {
                s.reset(count, cx);
                s.scroll_to_end(cx);
            });
            self.emit_navigation(AppCommand::EditAndBranch {
                conversation_id: conv_id,
                target_message_id: target_id,
                new_content: content,
                attachments,
                provider_id: model.provider_id,
                provider: model.provider,
                model_id: model.model_id,
                params: self.state.model_params.clone(),
                use_knowledge,
                preset_id: self.state.active_preset_for_command(),
            });
            self.composer_edit_sent(conv_id);
            cx.notify();
            return;
        }

        // #26: Never send to a conversation that was not created when active_tree is None.
        // StartConversation creates it and sends the message in one step, so the message is not
        // held here, where quitting would lose it.
        if let Some(tree) = &self.state.active_tree {
            let conv_id = tree.conversation().id;
            self.emit_command(AppCommand::SendMessage {
                conversation_id: conv_id,
                // Resolve ordinary follow-ups against the engine's current active leaf at
                // execution time so queued CompactBranch / SwitchBranch commands take effect first.
                parent_id: None,
                content,
                attachments,
                provider_id: model.provider_id,
                provider: model.provider,
                model_id: model.model_id,
                params: self.state.model_params.clone(),
                use_knowledge,
                preset_id: self.state.active_preset_for_command(),
            });
            if is_one_off && !makes_image {
                self.rebind_after_one_off_turn();
            }
            self.composer_message_sent(conv_id, cx);
        } else if let Some(chat) = new_chat {
            let request_id = self.state.begin_create_conversation();
            let title = if self.state.auto_title_mode != shale_core::AutoTitleMode::Off {
                Some(shale_core::generate_auto_title(&content))
            } else {
                None
            };
            self.state.pending_sends.push(PendingSend {
                request_id,
                content: content.clone(),
                attachments: attachments.clone(),
                provider_id: model.provider_id,
                provider: model.provider,
                model_id: model.model_id.clone(),
                params: chat.params.clone(),
                use_knowledge,
                knowledge_overrides: self.state.draft_knowledge_overrides.clone(),
            });
            let conversation_id = ConversationId::new();
            self.emit_command(AppCommand::StartConversation {
                request_id: Some(request_id),
                conversation_id,
                title,
                folder_id,
                selection: Some((chat.binding(), chat.params.clone())),
                preset_id: self.state.preset_for_command(chat.preset_id),
                content,
                attachments,
                provider_id: model.provider_id,
                provider: model.provider,
                model_id: model.model_id,
                params: chat.params,
                use_knowledge,
                knowledge_overrides: self.state.draft_knowledge_overrides.clone(),
            });
            self.composer_message_sent(conversation_id, cx);
        }
        cx.notify();
    }

    pub(crate) fn toggle_context_budget_popover(&mut self, cx: &mut Context<Self>) {
        self.state.context_budget_popover_open = !self.state.context_budget_popover_open;
        if self.state.context_budget_popover_open {
            self.state.slash_menu_open = false;
        }
        cx.notify();
    }

    pub(crate) fn compact_active_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = &self.state.active_tree else {
            self.state.push_notification(
                NotificationLevel::Info,
                "Nothing to Compact",
                "Open a conversation with messages before compacting.",
            );
            cx.notify();
            return;
        };
        let Some(pivot_message_id) = tree.conversation().active_leaf else {
            self.state.push_notification(
                NotificationLevel::Info,
                "Nothing to Compact",
                "The active branch has no messages to summarize.",
            );
            cx.notify();
            return;
        };
        let conversation_id = tree.conversation().id;
        if self.refuse_missing_preset(cx) {
            return;
        }
        // The palette and the shortcut reach this even while the compact buttons are disabled.
        if self.state.compaction_in_progress {
            self.state.push_notification(
                NotificationLevel::Info,
                "Compaction In Progress",
                format!(
                    "This conversation is already being compacted. Press {} to stop.",
                    platform_shortcut("⌘.", "Ctrl+.")
                ),
            );
            cx.notify();
            return;
        }
        if self.state.is_streaming() {
            self.state.push_notification(
                NotificationLevel::Info,
                "Reply In Progress",
                "Wait for the reply to finish or stop it, then compact.",
            );
            cx.notify();
            return;
        }
        let Ok(provider_id) = self.chat_request_provider(cx) else {
            return;
        };
        let command = AppCommand::CompactBranch {
            conversation_id,
            pivot_message_id: Some(pivot_message_id),
            provider_id,
            provider: self.state.active_provider,
            model_id: self.state.active_model_id.clone(),
            params: self.state.model_params.clone(),
        };
        self.request_paid_command(
            PaidAction::CompactBranch,
            conversation_id,
            command,
            window,
            cx,
        );
    }

    pub(crate) fn regenerate_active_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = &self.state.active_tree else {
            self.state.push_notification(
                NotificationLevel::Info,
                "Nothing to Title",
                "Open a conversation before regenerating its title.",
            );
            cx.notify();
            return;
        };
        let conversation_id = tree.conversation().id;
        if self.refuse_missing_preset(cx) {
            return;
        }
        let Ok(provider_id) = self.chat_request_provider(cx) else {
            return;
        };
        let command = AppCommand::RegenerateTitle {
            conversation_id,
            provider_id,
            provider: self.state.active_provider,
            model_id: self.state.active_model_id.clone(),
            local_only: self.state.model_params.local_only,
        };
        self.request_paid_command(
            PaidAction::RegenerateTitle,
            conversation_id,
            command,
            window,
            cx,
        );
    }

    pub(crate) fn submit_arena(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_arena_inner(false, window, cx);
    }

    pub(crate) fn confirm_over_budget_arena_send(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.pending_arena_over_budget_confirm = false;
        match self.state.pending_arena_retry_column.take() {
            Some(idx) => self.retry_arena_column_inner(idx, true, cx),
            None => self.submit_arena_inner(true, window, cx),
        }
    }

    /// Returns `true` when sending to `targets` needs an over-budget confirmation first.
    fn arena_send_needs_budget_confirm(&self, targets: &[ArenaTarget]) -> bool {
        self.state
            .requires_over_budget_confirm(targets.iter().any(|t| {
                !self
                    .state
                    .is_free_request(t.provider_id, t.provider_kind, &t.model_id)
            }))
    }

    /// Opens Arena mode with the open conversation up to `leaf_id` as context.
    pub(crate) fn open_arena_from(
        &mut self,
        leaf_id: MessageId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.set_arena_branch_point(leaf_id) {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Arena unavailable here",
                "Wait for the current reply to finish, or stop it first.",
            );
            cx.notify();
            return;
        }
        self.state.arena_history.open = false;
        self.set_mode(AppMode::Arena, window, cx);
        self.ensure_arena_composer_input(window, cx)
            .update(cx, |s, cx| s.focus(window, cx));
    }

    pub(crate) fn stop_arena_column(&mut self, column_index: usize, cx: &mut Context<Self>) {
        if let Some(session_id) = self.state.arena_session.as_ref().map(|s| s.id) {
            self.emit_command(AppCommand::StopArenaColumn {
                session_id,
                column_index,
            });
        }
        cx.notify();
    }

    pub(crate) fn retry_arena_column(&mut self, column_index: usize, cx: &mut Context<Self>) {
        self.retry_arena_column_inner(column_index, false, cx);
    }

    fn retry_arena_column_inner(
        &mut self,
        column_index: usize,
        bypass_budget_confirm: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((session_id, params)) = self.state.arena_session.as_ref().and_then(|session| {
            let col = session.columns.get(column_index)?;
            (!col.status.is_in_progress()).then(|| (session.id, col.params.clone()))
        }) else {
            return;
        };
        let Some(mut target) = self
            .state
            .resolved_arena_targets()
            .into_iter()
            .nth(column_index)
        else {
            return;
        };
        // Compare like with like: the retry uses the parameters the column first ran with.
        target.params = params;
        // The answer stays on screen if the provider is unclear. Whether the chat of this run may
        // go to a hosted card is up to the engine, because another chat can be open here.
        if let Some(message) = self.state.loading_message(NOTHING_SENT) {
            self.ask_for_provider(message, cx);
            return;
        }
        match self.state.request_provider_id(
            target.provider_id,
            target.provider_kind,
            &target.model_id,
        ) {
            Ok(id) => target.provider_id = id,
            Err(err) => {
                self.ask_for_provider(format!("{}: {err}", target.model_id), cx);
                return;
            }
        }
        if !bypass_budget_confirm
            && self.arena_send_needs_budget_confirm(std::slice::from_ref(&target))
        {
            self.state.pending_arena_over_budget_confirm = true;
            self.state.pending_arena_retry_column = Some(column_index);
            cx.notify();
            return;
        }
        self.emit_arena_command(AppCommand::RetryArenaColumn {
            window_id: self.state.window_id,
            session_id,
            column_index,
            target,
            may_leave_device: false,
        });
        cx.notify();
    }

    /// Emits an Arena request and keeps it in case the engine asks about it.
    fn emit_arena_command(&mut self, command: AppCommand) {
        self.state.pending_arena_leave = None;
        self.state.submitted_arena_command = Some(command.clone());
        self.emit_command(command);
    }

    /// Sends the Arena request that was held because its chat ran locally.
    pub(crate) fn confirm_arena_leaves_device(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.ensure_arena_composer_input(window, cx);
        let is_current = self
            .state
            .active_arena_leave(&input.read(cx).value())
            .is_some();
        let Some(pending) = self.state.pending_arena_leave.take().filter(|_| is_current) else {
            cx.notify();
            return;
        };
        let mut command = pending.command;
        match &mut command {
            AppCommand::RunArenaFromConversation {
                may_leave_device, ..
            } => {
                *may_leave_device = pending.columns;
                input.update(cx, |s, cx| s.set_value("", window, cx));
            }
            AppCommand::RetryArenaColumn {
                may_leave_device, ..
            } => *may_leave_device = true,
            _ => {}
        }
        self.emit_arena_command(command);
        cx.notify();
    }

    /// Continues a completed Arena column in chat.
    ///
    /// A run that continued a conversation goes back to it, with the answers as branches. Any
    /// other run becomes a new conversation.
    pub(crate) fn continue_arena_column(
        &mut self,
        session_id: shale_core::ArenaSessionId,
        column_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self
            .state
            .arena_session
            .as_mut()
            .filter(|s| s.id == session_id)
        else {
            return;
        };
        let Some(col) = session
            .columns
            .get(column_index)
            .filter(|col| col.has_answer())
        else {
            return;
        };
        let Some(context) = session.context else {
            let prompt = session.prompt.clone();
            let response = col.content.clone();
            let col = col.clone();
            let source = self.state.arena_answer_source(&col);
            let is_imported = session_id.is_foreign();
            let answer = PromotedAnswer {
                text: response,
                status: shale_core::MessageStatus::Complete,
                usage: None,
                latency: None,
                pricing: None,
            };
            self.emit_promote_to_chat(prompt, answer, source, is_imported);
            self.set_mode(AppMode::Chat, window, cx);
            return;
        };
        let _ = session.pick_winner(column_index);
        let conversation_id = context.conversation_id;
        self.emit_command(AppCommand::PickArenaWinner {
            session_id,
            column_index,
        });
        if self.state.active_tree.as_ref().map(|t| t.conversation().id) != Some(conversation_id) {
            self.state.highlighted_message_id = None;
            self.emit_command(AppCommand::SelectConversation { conversation_id });
        }
        self.set_mode(AppMode::Chat, window, cx);
    }

    fn submit_arena_inner(
        &mut self,
        bypass_budget_confirm: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let arena_input = self.ensure_arena_composer_input(window, cx);
        let prompt = arena_input.read(cx).value().trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        // Running with edits still in the parameter editor must use them, not drop them.
        if !self.apply_arena_param_editor(cx) {
            return;
        }
        // The columns may still name built-in cards.
        if let Some(message) = self.state.loading_message(NOTHING_SENT) {
            self.ask_for_provider(message, cx);
            return;
        }
        let mut targets: Vec<ArenaTarget> = self.state.resolved_arena_targets();
        // Keyboard submits bypass the disabled Run button. Keep the prompt: the notice above it
        // already says which provider needs attention.
        if targets.is_empty() || !self.state.unready_arena_targets().is_empty() {
            return;
        }
        // An unclear column holds back only itself. The engine shows the reason in that column.
        let mut refused = Vec::new();
        for (index, target) in targets.iter_mut().enumerate() {
            match self.state.request_provider_id(
                target.provider_id,
                target.provider_kind,
                &target.model_id,
            ) {
                Ok(id) => target.provider_id = id,
                Err(err) => {
                    // The engine knows neither the active preset nor which card lists the model
                    // and might accept the ID, so the column must say that it is undecided. It
                    // sees a removed card itself, and then names that reason.
                    if !matches!(err, ProviderChoiceError::Unavailable(_)) {
                        target.provider_id = Some(ProviderId::UNRESOLVED);
                    }
                    refused.push(format!("Column {} ({}): {err}", index + 1, target.model_id));
                }
            }
        }
        if refused.len() == targets.len() {
            self.ask_for_provider(refused.join("\n"), cx);
            return;
        }
        if !bypass_budget_confirm && self.arena_send_needs_budget_confirm(&targets) {
            self.state.pending_arena_over_budget_confirm = true;
            self.state.pending_arena_retry_column = None;
            cx.notify();
            return;
        }
        self.state.pending_arena_over_budget_confirm = false;
        if !refused.is_empty() {
            self.ask_for_provider(refused.join("\n"), cx);
        }
        arena_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.arena_restored_prompt = None;
        self.state.arena_slots = targets.clone();
        self.state.arena_history.open = false;

        if let Some(point) = &self.state.arena_branch_point {
            let run = AppCommand::RunArenaFromConversation {
                window_id: self.state.window_id,
                conversation_id: point.conversation_id,
                leaf_id: point.leaf_id,
                prompt,
                targets,
                // The engine searches only the folders that this conversation uses, which may
                // not be the open one.
                use_knowledge: self.state.knowledge_rag_enabled
                    && !self.state.knowledge_folders.is_empty(),
                may_leave_device: Vec::new(),
            };
            self.emit_arena_command(run);
        } else {
            self.emit_command(AppCommand::RunArena {
                window_id: self.state.window_id,
                prompt,
                targets,
            });
        }
        cx.notify();
    }

    /// Returns the active Arena session ID if any of its columns are pending or streaming.
    pub(crate) fn streaming_arena_session_id(&self) -> Option<shale_core::ArenaSessionId> {
        self.state.arena_session.as_ref().and_then(|session| {
            session
                .columns
                .iter()
                .any(|col| col.status.is_in_progress())
                .then_some(session.id)
        })
    }

    pub(crate) fn stop_arena(&mut self, cx: &mut Context<Self>) {
        if let Some(session_id) = self.streaming_arena_session_id() {
            self.emit_command(AppCommand::StopArena { session_id });
        }
        cx.notify();
    }

    /// Whether [`Self::stop_generation`] has a response, a paused tool call or a compaction to cancel.
    pub(crate) fn can_stop_generation(&self) -> bool {
        if self.state.quick_ask_open {
            return self.state.quick_ask.is_streaming
                || self.state.quick_ask.active_request_id.is_some();
        }
        match self.state.mode {
            AppMode::Chat => {
                self.state.is_streaming()
                    || self.state.first_pending_tool_call().is_some()
                    || self.state.compaction_in_progress
            }
            AppMode::Arena => self.state.is_arena_streaming(),
            AppMode::Settings => false,
        }
    }

    pub(crate) fn stop_generation(&mut self, cx: &mut Context<Self>) {
        if self.state.quick_ask_open {
            self.cancel_quick_ask(cx);
            cx.notify();
            return;
        }
        match self.state.mode {
            AppMode::Chat => {
                if let Some(tree) = &self.state.active_tree {
                    let conv_id = tree.conversation().id;
                    let msg_id = self.state.streaming_message_id();
                    self.emit_command(AppCommand::StopGeneration {
                        conversation_id: conv_id,
                        message_id: msg_id,
                    });
                }
            }
            AppMode::Arena => {
                if let Some(session_id) = self.streaming_arena_session_id() {
                    self.emit_command(AppCommand::StopArena { session_id });
                }
            }
            AppMode::Settings => {}
        }
        cx.notify();
    }

    pub(crate) fn switch_branch(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        delta: isize,
        cx: &mut Context<Self>,
    ) {
        let switched = self.state.active_tree.as_mut().is_some_and(|tree| {
            tree.conversation().id == conversation_id
                && tree.switch_sibling(message_id, delta).is_ok()
        });
        if switched {
            // The message in question may not be on the branch shown now.
            self.state.pending_delete_message_id = None;
            self.state.rebuild_active_path_cache();
            let count = self.state.active_message_count();
            self.scroller.update(cx, |s, cx| s.reset(count, cx));
        }
        self.emit_navigation(AppCommand::SwitchBranch {
            conversation_id,
            message_id,
            delta,
        });
        cx.notify();
    }

    /// Emits the deletion the user just confirmed. The row stays until the engine answers with
    /// `CoreEvent::MessageDeleted`, because it refuses while the subtree is streaming.
    /// Edits and "Continue" in the conversation are held back until then.
    pub(crate) fn confirm_delete_message(&mut self, cx: &mut Context<Self>) {
        if let Some(message_id) = self.state.pending_delete_message_id.take()
            && let Some(tree) = self.state.active_tree.as_ref()
            && tree.get(message_id).is_some()
        {
            let conversation_id = tree.conversation().id;
            if self
                .state
                .deleting_messages
                .insert((conversation_id, message_id))
            {
                self.emit_command(AppCommand::DeleteMessage {
                    conversation_id,
                    message_id,
                });
            }
        }
        cx.notify();
    }

    pub(crate) fn select_branch_node(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        cx: &mut Context<Self>,
    ) {
        let switched = self.state.active_tree.as_mut().is_some_and(|tree| {
            tree.conversation().id == conversation_id && tree.switch_to_branch(message_id).is_ok()
        });
        if switched {
            // The message in question may not be on the branch shown now.
            self.state.pending_delete_message_id = None;
            self.state.rebuild_active_path_cache();
            let count = self.state.active_message_count();
            self.scroller.update(cx, |s, cx| s.reset(count, cx));
        }
        self.emit_navigation(AppCommand::SelectBranchNode {
            conversation_id,
            message_id,
        });
        cx.notify();
    }

    pub(crate) fn approve_tool_call(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call_id: ToolCallId,
        cx: &mut Context<Self>,
    ) {
        let mut updated = false;
        if let Some(tree) = &mut self.state.active_tree
            && tree.conversation().id == conversation_id
            && let Some(msg) = tree.get_mut(message_id)
            && let Some(tc) = msg.tool_calls.iter_mut().find(|c| c.id == tool_call_id)
        {
            tc.approval = ToolApprovalState::Approved;
            updated = true;
        }
        if updated {
            self.state.invalidate_active_path_cache();
        }
        self.emit_command(AppCommand::ApproveToolCall {
            conversation_id,
            message_id,
            tool_call_id,
        });
        cx.notify();
    }

    pub(crate) fn deny_tool_call(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_call_id: ToolCallId,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        let mut updated = false;
        if let Some(tree) = &mut self.state.active_tree
            && tree.conversation().id == conversation_id
            && let Some(msg) = tree.get_mut(message_id)
            && let Some(tc) = msg.tool_calls.iter_mut().find(|c| c.id == tool_call_id)
        {
            tc.approval = ToolApprovalState::Denied {
                reason: reason.clone(),
            };
            updated = true;
        }
        if updated {
            self.state.invalidate_active_path_cache();
        }
        self.emit_command(AppCommand::DenyToolCall {
            conversation_id,
            message_id,
            tool_call_id,
            reason,
        });
        cx.notify();
    }

    /// Returns `true` when the composer holds something the user is preparing to send: text,
    /// attachments, a URL that is still being fetched, a prompt template whose fields are being
    /// filled in, or a send held back by the budget check.
    pub(crate) fn composer_holds_draft(&self, cx: &App) -> bool {
        !self.composer_input.read(cx).value().is_empty()
            || !self.state.composer_attachments.is_empty()
            || !self.state.pending_url_fetches.is_empty()
            || self.active_prompt_vars.is_some()
            || self.state.pending_over_budget_confirm
            || self.state.pending_text_only_images_confirm
            || self.state.active_pending_paid_command().is_some()
    }

    /// Decides whether the approve/deny shortcuts may answer the pending tool call. They share
    /// their keys with text editing and sending, so a focused text input keeps them. The one
    /// exception is an empty composer, which has nothing to edit or send and holds focus by
    /// default. The composer's buttons, chips and menus follow the composer's rule.
    ///
    /// A composer that was emptied while the modifier key is still down does not count yet.
    /// Otherwise holding or repeating Ctrl+Backspace to clear a draft would go on to deny the
    /// tool call, and repeating Cmd/Ctrl+Enter after a send would approve it.
    ///
    /// A draft also blocks the shortcuts while focus is outside the composer: the user may mean
    /// to send it, and an approval cannot be taken back.
    fn approval_shortcut_applies(&self, window: &Window, cx: &App) -> bool {
        self.approval_shortcut_allowed_by_focus(window, cx)
            && !(self.composer_had_draft_since_modifier_change
                && self.is_composer_area_focused(window))
    }

    fn is_composer_area_focused(&self, window: &Window) -> bool {
        window
            .context_stack()
            .iter()
            .any(|context| context.contains("ShaleComposerArea"))
    }

    fn approval_shortcut_allowed_by_focus(&self, window: &Window, cx: &App) -> bool {
        if self.composer_holds_draft(cx) {
            return false;
        }
        let composer_focus = self.composer_input.read(cx).focus_handle(cx);
        composer_focus.is_focused(window)
            || !window
                .context_stack()
                .iter()
                .any(|context| context.contains("Input"))
    }

    /// Records a key press for the [`ApprovalKeyGuard`], whatever that press goes on to do.
    fn track_approval_key_press(&self, keystroke: &Keystroke, cx: &mut Context<Self>) {
        let with_modifier = keystroke.modifiers.secondary(cx);
        let platform_repeat = platform_reports_repeat(cx);
        ApprovalKeyGuard::update(cx, |guard| {
            guard.press(keystroke, with_modifier, platform_repeat);
        });
        if ApprovalKeyGuard::current(cx).press_is_swallowed() {
            cx.stop_propagation();
        }
    }

    fn handle_capture_key_up(
        &mut self,
        event: &KeyUpEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        ApprovalKeyGuard::update(cx, |guard| guard.release(&event.keystroke));
        cx.default_global::<answer_guard::ActivationKeys>()
            .release(&event.keystroke.key);
    }

    fn handle_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Other modifiers may change while the shortcut modifier stays down.
        let modifier_down = event.modifiers.secondary(cx);
        // On macOS, GPUI drops the release of a modifier that was pressed in another window. The
        // next press then shows that there was a release: `⌘` is down alone, and this window last
        // saw it up.
        let missed_release = cfg!(target_os = "macos")
            && modifier_down
            && !self.shortcut_modifier_seen_down
            && event.modifiers.number_of_modifiers() == 1;
        self.shortcut_modifier_seen_down = modifier_down;
        ApprovalKeyGuard::update(cx, |guard| {
            if missed_release {
                guard.set_modifier(false);
            }
            guard.set_modifier(modifier_down);
        });
        self.composer_had_draft_since_modifier_change = self.composer_holds_draft(cx);
        if self.state.has_active_pending_approval() {
            cx.notify();
        }
    }

    /// Returns `true` when the approve or deny key that is being handled may answer the pending
    /// tool call. Otherwise the key goes on to its usual command.
    fn approval_key_answers(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        if !ApprovalKeyGuard::current(cx).press_is_repeat()
            && self.approval_shortcut_applies(window, cx)
        {
            return true;
        }
        // The composer may consume this key and end up empty without a text change event, for
        // example when it runs a slash command.
        self.composer_had_draft_since_modifier_change |= self.composer_holds_draft(cx);
        cx.propagate();
        false
    }

    /// Returns `true` when pressing the approve and deny shortcuts now would answer the pending
    /// tool call: both keys resolve to Shale's actions, and the handlers would accept them.
    fn approval_shortcuts_answer_pending_call(&self, window: &Window, cx: &App) -> bool {
        if !self.state.has_active_pending_approval()
            || !self.approval_shortcut_allowed_by_focus(window, cx)
            || self.elicitation_just_ended(window)
        {
            return false;
        }
        // With no modifier held, the shortcut starts with a modifier press, which resets the
        // draft flag. Only a modifier that is already down keeps the keys blocked by it.
        let modifier_down = window.modifiers().modified();
        if !ApprovalKeyGuard::current(cx).next_press_can_answer(modifier_down)
            || (modifier_down && !self.approval_shortcut_applies(window, cx))
        {
            return false;
        }
        let context_stack = window.context_stack();
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let resolves_to = |keystroke: &'static str, action: &dyn Action| {
            Keystroke::parse(keystroke).is_ok_and(|keystroke| {
                keymap
                    .bindings_for_input(&[keystroke], &context_stack)
                    .0
                    .first()
                    .is_some_and(|binding| binding.action().partial_eq(action))
            })
        };
        resolves_to(
            platform_shortcut("cmd-enter", "ctrl-enter"),
            &ApprovePendingTool,
        ) && resolves_to(
            platform_shortcut("cmd-backspace", "ctrl-backspace"),
            &DenyPendingTool,
        )
    }

    /// Updates the approval card's shortcut hints once the current frame is drawn. The keys
    /// depend on which element has focus, and an element that this frame adds, such as a find bar
    /// that just opened, is not in the focus tree while the frame is still rendering.
    fn schedule_approval_hint_sync(&self, window: &Window, cx: &mut Context<Self>) {
        cx.defer_in(window, |this, window, cx| {
            let visible = this.approval_shortcuts_answer_pending_call(window, cx);
            if this.approval_hints_visible != visible {
                this.approval_hints_visible = visible;
                cx.notify();
            }
        });
    }

    pub(crate) fn approve_first_pending_tool_call(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.state.has_active_pending_approval() {
            return false;
        }
        let Some((conv_id, msg_id, tc_id)) = self.state.first_pending_tool_call() else {
            return false;
        };
        self.approve_tool_call(conv_id, msg_id, tc_id, cx);
        true
    }

    pub(crate) fn deny_first_pending_tool_call(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.state.has_active_pending_approval() {
            return false;
        }
        let Some((conv_id, msg_id, tc_id)) = self.state.first_pending_tool_call() else {
            return false;
        };
        self.deny_tool_call(conv_id, msg_id, tc_id, "Denied by user".into(), cx);
        true
    }

    fn select_preset_hotkey(&mut self, slot: u8, window: &mut Window, cx: &mut Context<Self>) {
        if self.refuse_choice_while_loading(cx) {
            return;
        }
        if let Some(preset_id) = self.state.select_preset_slot(slot) {
            self.save_applied_preset(preset_id, window, cx);
            cx.notify();
        }
    }
}

impl Focusable for ShaleRootView {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Mouse handling for the PRIMARY selection, on systems that have one.
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn primary_selection_listeners(cx: &Context<ShaleRootView>) -> Option<gpui_kit::AnyElement> {
    Some(primary_selection::mouse_listeners(cx).into_any_element())
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", test)))]
fn primary_selection_listeners(_: &Context<ShaleRootView>) -> Option<gpui_kit::AnyElement> {
    None
}

impl Render for ShaleRootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(probe) = &self.latency_probe {
            probe.begin_render(window, cx, self.state.active_message_count());
        }
        self.ensure_visible_inputs(window, cx);
        #[cfg(test)]
        {
            self.render_count += 1;
        }
        self.note_render_for_frame_sampler(window, cx);
        self.sync_arena_scroll_from_drift();
        self.sync_live_input_values(cx);
        self.attachment_cache.get_mut().begin_render();
        // The model, chat, branch and budget can change in many places (pickers, presets,
        // shortcuts, settings, engine events), so over-budget questions are checked here,
        // before their banner is drawn.
        self.state.drop_stale_over_budget_confirms();
        self.tool_image_cache.get_mut().begin_render();
        self.settle_watched_activity(cx);
        self.expire_picked_export_path(window, cx);

        let p = ShalePalette::from_app(cx);
        let sans = cx.theme().font_family.clone();

        if self.state.standalone_quick_ask {
            return div()
                .id("shale-standalone-quick-ask")
                .role(AccessRole::Application)
                .aria_label("Shale Quick Ask")
                .key_context("Shale")
                .test_support()
                .track_focus(&self.focus_handle)
                .size_full()
                .overflow_hidden()
                .font_family(sans)
                .flex()
                .items_start()
                .justify_center()
                .p(px(16.))
                .capture_key_down(cx.listener(Self::handle_capture_key_down))
                // The approval keys are tracked in every window. See `ApprovalKeyGuard`.
                .capture_key_up(cx.listener(Self::handle_capture_key_up))
                .on_modifiers_changed(cx.listener(Self::handle_modifiers_changed))
                .on_action(cx.listener(|this, _: &SendPrompt, window, cx| {
                    this.promote_quick_ask(window, cx);
                }))
                .on_action(cx.listener(|this, _: &StopGeneration, _, cx| {
                    this.cancel_quick_ask(cx);
                }))
                .on_action(cx.listener(|this, _: &DismissOverlay, window, cx| {
                    if !this.dismiss_quick_ask_transient(window, cx) {
                        this.dismiss_quick_ask(window, cx);
                    }
                }))
                .child(self.render_quick_ask_card(window, cx))
                .children(primary_selection_listeners(cx))
                .children(self.render_live_regions(window, cx))
                .into_any_element();
        }

        self.sync_shown_elicitation(window, cx);
        // Checked here because many paths lead to the page, and an answer can get lost.
        if let Some(period) = self.state.take_missing_usage_period() {
            self.emit_command(AppCommand::RequestCostSummary { period });
        }

        // Remember drafts that never pass through a text change event, such as attachments and URL
        // fetches. A fetch can fail and leave the composer empty while the modifier key is down.
        self.composer_had_draft_since_modifier_change |= self.composer_holds_draft(cx);
        if self.approval_hints_visible || self.state.has_active_pending_approval() {
            self.schedule_approval_hint_sync(window, cx);
        }

        let center = match self.state.mode {
            AppMode::Chat => {
                self.sync_message_list_zoom(cx);
                self.render_thread(window, cx).into_any_element()
            }
            AppMode::Arena => self.render_arena(window, cx).into_any_element(),
            AppMode::Settings => self.render_settings(window, cx).into_any_element(),
        };
        // Chat places the card above its composer. Elsewhere it goes below the
        // page, because a tool call can wait while the user looks at something else.
        let center = match self.state.mode {
            AppMode::Chat => center,
            AppMode::Arena | AppMode::Settings => match self.render_elicitation_card(cx) {
                Some(card) => v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .min_h_0()
                    .child(center)
                    .child(card)
                    .into_any_element(),
                None => center,
            },
        };

        let viewport_w: f32 = window.viewport_size().width.into();
        let show_artifact_pane = self.state.mode == AppMode::Chat && self.state.artifact_pane.open;
        let show_inspector = self.state.mode == AppMode::Chat
            && !(show_artifact_pane
                && viewport_w < crate::state::ARTIFACT_PANE_AUTO_COLLAPSE_WIDTH);

        let recording_global_shortcut = self.state.recording_global_shortcut
            && self.state.mode == AppMode::Settings
            && self.state.settings_tab == SettingsTab::Keybindings;
        let key_ctx = if recording_global_shortcut {
            "ShaleRecordingShortcut"
        } else if self.state.pending_delete.is_some() || self.state.folder_ui.editor.is_some() {
            // No workspace shortcut may act behind the dialog; Escape is handled in
            // `handle_capture_key_down`.
            "ShaleConfirmingDelete"
        } else if self.state.has_active_pending_approval()
            // Keys pressed on a server's question never answer a tool call.
            && !self.elicitation_focus.contains_focused(window, cx)
        {
            "Shale PendingApproval"
        } else {
            "Shale"
        };

        let mut root = v_flex()
            .id("shale-root")
            .role(AccessRole::Application)
            .aria_label("Shale")
            .key_context(key_ctx)
            .test_support()
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .bg(p.background)
            .text_color(p.foreground)
            .font_family(sans)
            .capture_key_down(cx.listener(Self::handle_capture_key_down))
            .capture_key_up(cx.listener(Self::handle_capture_key_up))
            .on_modifiers_changed(cx.listener(Self::handle_modifiers_changed))
            // Always present, because only a change of its text is announced.
            .child(
                LiveRegion::new("elicitation-announcement", self.elicitation_announcement())
                    .absolute()
                    .size_0()
                    .overflow_hidden(),
            )
            // Always present, so that it is drawn when it gets the focus.
            .child(self.render_ended_elicitation_focus(cx))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                if this.state.command_palette_open {
                    this.close_command_palette(window, cx);
                    this.restore_dialog_overlay_origin(window, cx);
                    cx.notify();
                } else {
                    this.open_command_palette(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleQuickAsk, window, cx| {
                this.toggle_quick_ask(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewChat, window, cx| {
                this.create_new_chat(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ApprovePendingTool, window, cx| {
                if this.approval_key_answers(window, cx) {
                    this.approve_first_pending_tool_call(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &DenyPendingTool, window, cx| {
                if this.approval_key_answers(window, cx) {
                    this.deny_first_pending_tool_call(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SendPrompt, window, cx| {
                if this.state.quick_ask_open {
                    this.promote_quick_ask(window, cx);
                } else if this.state.mode == AppMode::Arena {
                    this.submit_arena(window, cx);
                } else if this.state.first_pending_tool_call().is_none()
                    || this.is_composer_area_focused(window)
                {
                    this.submit_composer(window, cx);
                }
                // While a tool call waits, a send ends its turn and denies it, so only the
                // composer itself may send the draft.
            }))
            .on_action(cx.listener(|this, _: &ToggleArenaMode, window, cx| {
                if this.state.quick_ask_open {
                    this.open_quick_ask_in_arena(window, cx);
                } else {
                    let next = if this.state.mode == AppMode::Arena {
                        AppMode::Chat
                    } else {
                        AppMode::Arena
                    };
                    this.set_mode(next, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SelectPreset1, window, cx| {
                this.select_preset_hotkey(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset2, window, cx| {
                this.select_preset_hotkey(2, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset3, window, cx| {
                this.select_preset_hotkey(3, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset4, window, cx| {
                this.select_preset_hotkey(4, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset5, window, cx| {
                this.select_preset_hotkey(5, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset6, window, cx| {
                this.select_preset_hotkey(6, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset7, window, cx| {
                this.select_preset_hotkey(7, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset8, window, cx| {
                this.select_preset_hotkey(8, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreset9, window, cx| {
                this.select_preset_hotkey(9, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                let sidebar_focused = this.sidebar_list_focus.contains_focused(window, cx)
                    || this
                        .sidebar_search_input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window);
                if this.state.mode == AppMode::Chat
                    && this.state.active_message_count() > 0
                    && !sidebar_focused
                {
                    this.open_in_chat_find(window, cx);
                } else {
                    this.state.sidebar_collapsed = false;
                    this.sidebar_search_input
                        .update(cx, |s, cx| s.focus(window, cx));
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &OpenGlobalSearch, window, cx| {
                this.open_global_search(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                this.step_ui_font_scale(0.05, cx);
                let pct = (this.state.ui_font_scale * 100.0).round() as u32;
                this.state.push_notification(
                    NotificationLevel::Info,
                    "Zoom",
                    format!("Zoom {pct}%"),
                );
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                this.step_ui_font_scale(-0.05, cx);
                let pct = (this.state.ui_font_scale * 100.0).round() as u32;
                this.state.push_notification(
                    NotificationLevel::Info,
                    "Zoom",
                    format!("Zoom {pct}%"),
                );
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| {
                this.set_ui_font_scale(1.0, cx);
                this.state
                    .push_notification(NotificationLevel::Info, "Zoom", "Zoom 100%");
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NewWindow, _, cx| {
                this.open_new_window(None, cx);
            }))
            .on_action(cx.listener(|this, _: &CyclePaneNext, window, cx| {
                this.cycle_pane_focus(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CyclePanePrev, window, cx| {
                this.cycle_pane_focus(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditAndBranch, window, cx| {
                if let Some(last_user) = this
                    .state
                    .active_messages()
                    .into_iter()
                    .rev()
                    .find(|m| m.role == shale_core::Role::User)
                {
                    let id = last_user.id;
                    this.start_edit_and_branch(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &StopGeneration, _, cx| {
                this.stop_generation(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleArtifactPane, window, cx| {
                this.toggle_artifact_pane(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CycleArtifactViewMode, _, cx| {
                if this.state.artifact_pane.open {
                    this.state.cycle_artifact_view_mode();
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &PrevArtifactVersion, _, cx| {
                if this.state.artifact_pane.open {
                    this.state.step_artifact_version(-1);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &NextArtifactVersion, _, cx| {
                if this.state.artifact_pane.open {
                    this.state.step_artifact_version(1);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &PrevDiffHunk, _, cx| {
                if this.state.artifact_pane.open {
                    this.state.step_diff_hunk(-1);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &NextDiffHunk, _, cx| {
                if this.state.artifact_pane.open {
                    this.state.step_diff_hunk(1);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &CopyActiveArtifact, _, cx| {
                if this.state.artifact_pane.open {
                    this.copy_active_artifact(cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &ToggleSystemPromptEditor, window, cx| {
                    this.toggle_system_prompt_editor(window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleTheme, _, cx| {
                let next = !this.state.is_dark;
                this.set_theme_dark(next, cx);
            }))
            .on_action(cx.listener(|this, _: &TogglePerfChip, window, cx| {
                this.set_show_perf_chip(!this.state.show_perf_chip, window, cx);
            }))
            .on_action(cx.listener(|this, _: &AttachFile, window, cx| {
                this.prompt_attach_files(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleDictation, window, cx| {
                this.toggle_dictation(window, cx);
            }))
            .on_action(cx.listener(|this, _: &PasteRaw, window, cx| {
                this.paste_raw_into_composer(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleContextBudget, _, cx| {
                this.toggle_context_budget_popover(cx);
            }))
            .on_action(cx.listener(|this, _: &CompactActiveBranch, window, cx| {
                this.compact_active_branch(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &RegenerateConversationTitle, window, cx| {
                    this.regenerate_active_title(window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &DismissOverlay, window, cx| {
                if this.is_rating_note_focused(window, cx) {
                    this.close_rating_note(window, cx);
                    return;
                }
                if this.is_folder_editor_on_top() {
                    this.dismiss_folder_editor(window, cx);
                    return;
                }
                if this.state.quick_ask_open
                    && !this.state.command_palette_open
                    && this.state.model_picker_target.is_none()
                    && !this.state.global_search_open
                    && !this.state.keyboard_cheatsheet_open
                    && !this.state.notification_history_open
                {
                    if !this.dismiss_quick_ask_transient(window, cx) {
                        this.dismiss_quick_ask(window, cx);
                    }
                    return;
                }
                let had_dialog_overlay = this.is_dialog_overlay_open();
                let dismissed_other = this.state.command_palette_open
                    || this.state.model_picker_target.is_some()
                    || this.state.quick_ask_open
                    || this.state.global_search_open
                    || this.state.keyboard_cheatsheet_open
                    || this.state.notification_history_open
                    || this.state.slash_menu_open
                    || this.state.mention_menu_open
                    || this.state.preview_attachment_id.is_some()
                    || this.state.context_budget_popover_open
                    || this.state.pending_over_budget_confirm
                    || this.state.pending_text_only_images_confirm
                    || this.state.pending_arena_over_budget_confirm
                    || this.state.pending_arena_leave.is_some()
                    || this.state.active_pending_paid_command().is_some()
                    || this.state.pending_delete_message_id.is_some()
                    || this.state.creating_folder
                    || this.state.renaming_folder_id.is_some()
                    || this.state.renaming_conversation_id.is_some()
                    || this.state.active_thread_menu_id.is_some()
                    || this.state.in_chat_find_open;
                // Only when `Esc` had nothing else to close, so that it cannot also discard fields.
                let cancels_prompt_fields = !dismissed_other
                    && this.state.mode == AppMode::Chat
                    && this.active_prompt_vars.is_some();
                let dismissed_transient = dismissed_other || cancels_prompt_fields;
                // Escape declines only the folder prompt on screen: not the folders waiting
                // behind it, and none at all while it closes something else or while
                // another mode hides the composer.
                let declines_folder_prompt = !dismissed_transient
                    && this.state.mode == AppMode::Chat
                    && !this.state.pending_folder_proposals.is_empty();
                let dismissed_transient = dismissed_transient || declines_folder_prompt;
                this.close_command_palette(window, cx);
                this.close_model_picker(window, cx);
                this.state.global_search_open = false;
                this.state.keyboard_cheatsheet_open = false;
                this.state.notification_history_open = false;
                this.state.slash_menu_open = false;
                this.state.mention_menu_open = false;
                this.state.mention_trigger = None;
                this.state.mention_selected = 0;
                let preview_opener = this.close_attachment_preview();
                this.state.context_budget_popover_open = false;
                this.state.clear_over_budget_confirms();
                this.state.pending_text_only_images_confirm = false;
                if declines_folder_prompt {
                    this.state.pending_folder_proposals.remove(0);
                }
                this.state.pending_delete_message_id = None;
                if cancels_prompt_fields {
                    this.cancel_prompt_var_fill(window, cx);
                }
                let was_creating_folder = this.state.creating_folder;
                this.state.creating_folder = false;
                if was_creating_folder {
                    this.state.bump_sidebar_generation();
                }
                this.state.renaming_folder_id = None;
                this.state.renaming_conversation_id = None;
                this.state.active_thread_menu_id = None;
                if this.state.in_chat_find_open {
                    this.close_in_chat_find_state(cx);
                }
                if !dismissed_transient && this.cancel_dictation() {
                    // Keep typing focus: only the recording was dismissed.
                    cx.notify();
                    return;
                }
                let mut closed_artifact_list = false;
                if !dismissed_transient && this.state.editing_message_id.is_some() {
                    this.cancel_edit_and_branch(window, cx);
                } else if !dismissed_transient
                    && this.state.mode == AppMode::Chat
                    && this.state.artifact_pane.open
                {
                    if this.state.artifact_pane.dropdown_open {
                        this.state.artifact_pane.dropdown_open = false;
                        closed_artifact_list = true;
                    } else {
                        this.close_artifact_pane(cx);
                    }
                } else if !dismissed_transient && this.state.mode == AppMode::Arena {
                    if this.state.arena_param_editor.is_some() {
                        this.state.arena_param_editor = None;
                    } else {
                        this.state.arena_history.open = false;
                    }
                }
                if had_dialog_overlay {
                    this.restore_dialog_overlay_origin(window, cx);
                } else if closed_artifact_list {
                    this.artifact_selector_focus.focus(window, cx);
                } else {
                    preview_opener
                        .as_ref()
                        .unwrap_or(&this.focus_handle)
                        .focus(window, cx);
                }
                cx.notify();
            }))
            // The menu bar dispatches these without going through the key context, so they are left
            // out while the delete dialog is open. macOS then disables their menu items.
            .when(self.state.pending_delete.is_none(), |root| {
                root.on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                    this.set_mode(AppMode::Settings, window, cx);
                }))
                .on_action(
                    cx.listener(|this, _: &ToggleKeyboardCheatSheet, window, cx| {
                        this.toggle_keyboard_cheatsheet(window, cx);
                    }),
                )
                .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                    this.state.sidebar_collapsed = !this.state.sidebar_collapsed;
                    this.persist_preferences();
                    cx.notify();
                }))
                .on_action(cx.listener(
                    |this, _: &ToggleInspector, window, cx| {
                        this.toggle_inspector(window, cx);
                    },
                ))
            })
            .on_mouse_move(
                cx.listener(|this, event: &gpui_kit::MouseMoveEvent, _, cx| {
                    if let Some((start_x, start_w)) = this.state.artifact_pane.resizing_anchor {
                        if event.pressed_button != Some(gpui_kit::MouseButton::Left) {
                            this.finish_artifact_pane_resize(cx);
                            return;
                        }
                        let cur_x: f32 = event.position.x.into();
                        let delta = start_x - cur_x;
                        this.state.artifact_pane.set_width(start_w + delta);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _: &gpui_kit::MouseUpEvent, _, cx| {
                    this.finish_artifact_pane_resize(cx);
                }),
            )
            .on_mouse_up_out(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _: &gpui_kit::MouseUpEvent, _, cx| {
                    this.finish_artifact_pane_resize(cx);
                }),
            )
            .child(self.render_titlebar(window, cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(self.render_sidebar(window, cx))
                    .child(center)
                    .when(show_artifact_pane, |this| {
                        this.child(self.render_artifact_pane(window, cx))
                    })
                    .when(show_inspector, |this| {
                        this.child(self.render_inspector(window, cx))
                    }),
            );

        root = root.children(primary_selection_listeners(cx));

        if let Some(editor) = self.state.folder_ui.editor.clone() {
            root = root.child(self.render_folder_editor(editor, cx));
        }

        if self.state.quick_ask_open {
            root = root.child(
                div()
                    .absolute()
                    .inset_0()
                    .child(self.render_quick_ask_overlay(window, cx)),
            );
        }

        if self.state.command_palette_open {
            root = root.child(self.render_command_palette(window, cx));
        }

        if self.state.model_picker_target.is_some() {
            root = root.child(self.render_model_picker(window, cx));
        }

        if self.state.global_search_open {
            root = root.child(self.render_global_search(window, cx));
        }

        if self.state.keyboard_cheatsheet_open {
            root = root.child(self.render_keyboard_cheatsheet(window, cx));
        }

        if let Some(pending) = &self.state.pending_delete {
            root = root.child(self.render_delete_confirm(pending, cx));
        }

        if self.state.notification_history_open {
            root = root.child(self.render_notification_history(cx));
        }

        self.sync_toast_focus_handles(window, cx);
        if !self.state.notifications.is_empty() {
            self.ensure_toast_timer(cx);
            root = root.child(self.render_toast_stack(window, cx));
        }
        root = root.children(self.render_live_regions(window, cx));

        if let Some(probe) = &self.latency_probe {
            let probe = probe.clone_handle();
            let weak_view = cx.entity().downgrade();
            let composer_input = self.composer_input.clone();
            let scroller = self.scroller.clone();
            root = root.child(
                div().absolute().w(px(0.)).h(px(0.)).child(
                    canvas(
                        |_, _, _| {},
                        move |_, _, window, cx| {
                            let composer_text = composer_input.read(cx).value();
                            let scroll_top = scroller.read(cx).logical_scroll_top();
                            probe.on_paint_commit(
                                &weak_view,
                                &composer_text,
                                scroll_top,
                                window,
                                cx,
                            );
                        },
                    )
                    .size_full(),
                ),
            );
        }

        root.into_any_element()
    }
}

/// How long after a click on an export button another click on it counts as a repeat.
const EXPORT_REPEAT_INTERVAL: Duration = Duration::from_secs(1);

/// Returns `true` if `path` may be shorter than the name the macOS save panel showed.
///
/// To undo an extra extension that macOS 15 sometimes adds, GPUI drops the last extension after
/// the panel has closed: `a.md.md` and `a.md.m` both arrive as `a.md`. The panel then asked about
/// the longer name, or about nothing. GPUI does not report this, but it only changes names with
/// exactly two dots, so every changed name has exactly one.
fn save_panel_may_have_shortened(path: &std::path::Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().matches('.').count() == 1)
}

/// Returns `name`, changed only if GPUI would shorten it as described at
/// [`save_panel_may_have_shortened`], so that the panel shows the name that is written.
fn name_kept_by_save_panel(name: &str) -> String {
    match name.split('.').collect::<Vec<_>>()[..] {
        [stem, middle, last] if middle == last => format!("{stem}.{last}"),
        [stem, middle, last] if middle.starts_with(last) => format!("{stem}-{middle}.{last}"),
        _ => name.to_owned(),
    }
}

/// An export destination that the user chose in the save panel.
struct PickedExport {
    conversation_id: ConversationId,
    /// Exactly what GPUI returned for the panel. On macOS, the name can be shorter than the one
    /// the panel showed: see [`save_panel_may_have_shortened`].
    path: std::path::PathBuf,
    /// Identifies the engine's answer about `path`.
    request_id: u64,
    /// What the panel's answer allows. Until the engine has looked at `path`, nothing may be
    /// replaced, so an export that comes sooner leads to a question.
    permission: SavePermission,
    /// The field text after it was filled. The field can drop or replace characters of `path`,
    /// so this only serves to notice that the user edited it.
    shown: String,
}

/// A question whether an export may replace the file at its destination.
struct ExportQuestion {
    conversation_id: ConversationId,
    format: shale_core::ExportFormat,
    destination: std::path::PathBuf,
    /// The file that the question is about. If it is another one by the time of the answer, the
    /// engine keeps it and Shale asks again.
    existing: shale_core::FileIdentity,
}

/// A click on one of the export buttons.
struct ExportClick {
    conversation_id: ConversationId,
    format: shale_core::ExportFormat,
    at: std::time::Instant,
    /// The text that the click left in the path field.
    text_after: String,
}

/// Returns the user's home directory from the environment, without any filesystem I/O.
fn home_dir_from_env() -> Option<std::path::PathBuf> {
    // On Windows, `HOME` may name the private home of an MSYS or Git shell.
    let (first, second) = if cfg!(windows) {
        ("USERPROFILE", "HOME")
    } else {
        ("HOME", "USERPROFILE")
    };
    std::env::var_os(first)
        .or_else(|| std::env::var_os(second))
        .map(std::path::PathBuf::from)
}

/// Returns the transport-specific placeholder for the MCP command/endpoint input.
pub(crate) fn mcp_target_placeholder(transport: McpFormTransport) -> &'static str {
    match transport {
        McpFormTransport::Stdio => "Command (e.g. npx -y @modelcontextprotocol/server-memory)",
        McpFormTransport::Http => "Endpoint URL (e.g. https://mcp.example.com/mcp)",
    }
}

/// Returns the transport-specific placeholder for an MCP secret row key input.
pub(crate) fn mcp_secret_key_placeholder(transport: McpFormTransport) -> &'static str {
    match transport {
        McpFormTransport::Stdio => "ENV_KEY (e.g. GITHUB_TOKEN)",
        McpFormTransport::Http => "Header-Name (e.g. Authorization)",
    }
}

/// Secret values of `transport` by key: environment variables or HTTP headers.
fn mcp_transport_secrets(transport: &McpTransport) -> &BTreeMap<String, String> {
    match transport {
        McpTransport::Stdio { env, .. } => env,
        McpTransport::Http { headers, .. } => headers,
    }
}

/// Quotes a single stdio command or argument token so [`split_mcp_args`] reconstructs it
/// losslessly.
///
/// Any empty token or token containing whitespace, single/double quotes, or backslashes is
/// quoted. Single quotes are preferred when the token contains no `'`, double quotes when it
/// contains `'` but no `"`, and POSIX-style `'a'"'"'b'` concatenation when it contains both.
pub(crate) fn quote_mcp_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_owned();
    }
    let needs_quote = arg
        .chars()
        .any(|c| c.is_whitespace() || c == '\'' || c == '"' || c == '\\');
    if !needs_quote {
        return arg.to_owned();
    }
    if !arg.contains('\'') {
        format!("'{arg}'")
    } else if !arg.contains('"') {
        format!("\"{arg}\"")
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

/// Joins stdio arguments into a single string that round-trips losslessly through
/// [`split_mcp_args`].
pub(crate) fn join_mcp_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote_mcp_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Splits a stdio command/arguments string respecting single and double quotes.
pub(crate) fn split_mcp_args(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut token_started = false;

    for ch in raw.chars() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                token_started = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                token_started = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if token_started || !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                    token_started = false;
                }
            }
            c => {
                current.push(c);
                token_started = true;
            }
        }
    }
    if token_started || !current.is_empty() {
        out.push(current);
    }
    out
}

/// Generates a stable, unique lowercase slug ID for a newly added MCP server.
pub(crate) fn slugify_mcp_server_id(
    name: &str,
    existing: &[(McpServerConfig, shale_core::McpServerStatus)],
) -> String {
    let mut base = String::new();
    let mut last_dash = false;
    for ch in name.to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch);
            last_dash = false;
        } else if !last_dash && !base.is_empty() {
            base.push('-');
            last_dash = true;
        }
    }
    while base.ends_with('-') {
        base.pop();
    }
    if base.is_empty() {
        base.push_str("mcp-server");
    }

    if !existing.iter().any(|(c, _)| c.id == base) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !existing.iter().any(|(c, _)| c.id == candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

/// Estimates the vertical pixel offset within a rendered message row for an
/// In-Chat Find occurrence so long messages scroll down to the matching line.
///
/// Leaves a small top-margin lead-in (`64px`) so the matching line stays clear
/// of the floating In-Chat Find bar.
pub(crate) fn estimate_in_chat_match_offset_px(msg: &Message, m: InChatFindMatch) -> Pixels {
    const LINE_HEIGHT_PX: f32 = 20.0;
    const APPROX_CHARS_PER_LINE: usize = 88;
    const TOP_LEAD_IN_PX: f32 = 64.0;

    let text = match m.field {
        InChatFindField::Reasoning => msg.reasoning.as_deref().unwrap_or(""),
        InChatFindField::Content => msg.content.as_str(),
    };
    let prefix = text.get(..m.start).unwrap_or("");
    if prefix.is_empty() {
        return px(0.);
    }

    let mut visual_lines: usize = 0;
    for line in prefix.split('\n') {
        let chars = line.chars().count();
        visual_lines = visual_lines.saturating_add(chars.div_ceil(APPROX_CHARS_PER_LINE).max(1));
    }
    // Subtract 1 because `split('\n')` includes the partial line containing `m.start`.
    let lines_before = visual_lines.saturating_sub(1);
    let estimated_px = lines_before as f32 * LINE_HEIGHT_PX;
    if estimated_px <= TOP_LEAD_IN_PX {
        px(0.)
    } else {
        px(estimated_px - TOP_LEAD_IN_PX)
    }
}

/// Builds the composer chip for a pasted image whose format providers accept.
fn pasted_image_attachment(
    id: AttachmentId,
    bytes: &[u8],
    mime_type: &str,
    extension: &str,
) -> Attachment {
    let dims = shale_core::ImageSize::from_bytes(bytes)
        .map(|size| format!("-{}x{}", size.width, size.height))
        .unwrap_or_default();
    Attachment {
        id,
        name: format!("pasted-image{dims}.{extension}"),
        mime_type: mime_type.to_owned(),
        kind: AttachmentKind::Image,
        size_bytes: bytes.len() as u64,
        path: None,
        data_base64: Some(encode_base64(bytes)),
    }
}

/// Converts a UTF-8 byte offset in `text` into a 0-based `(line, char_col)` [`gpui_kit::component::input::Position`].
pub(crate) fn byte_offset_to_position(
    text: &str,
    byte_offset: usize,
) -> gpui_kit::component::input::Position {
    let mut clamped = byte_offset.min(text.len());
    while clamped > 0 && !text.is_char_boundary(clamped) {
        clamped -= 1;
    }
    let prefix = &text[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() as u32;
    let line_start = prefix.rfind('\n').map_or(0, |i| i + 1);
    let character = prefix[line_start..].chars().count() as u32;
    gpui_kit::component::input::Position::new(line, character)
}

/// Why the pressed key cannot be a global shortcut, if it cannot.
///
/// GPUI reports the character that a key types, not the key. When Shift changes
/// that character, GPUI also leaves Shift out, so `Alt+Shift+7` arrives as
/// `Alt+/` on a German keyboard. Only `held`, the modifiers that the window saw
/// go down, still shows that Shift was part of the shortcut.
fn unrecordable_key(keystroke: &Keystroke, held: Modifiers) -> Option<String> {
    let key = &keystroke.key;
    if held.shift && !keystroke.modifiers.shift {
        return Some(format!(
            "On this keyboard layout, Shift turns the key into '{key}', and Shale cannot tell which key that is. Leave out Shift, or use Shift with a letter or a function key."
        ));
    }
    KeyCode::parse_token(key).is_none().then(|| {
        format!(
            "Shale cannot use '{key}' for a global shortcut. Choose a letter, a digit, a function key, or a key such as Space or Home."
        )
    })
}

#[cfg(test)]
mod path_picker_tests {
    use super::*;

    // GPUI's simulated dialogs can only answer or cancel, so the failure is passed in directly.
    /// Repeats what GPUI does to a name after the macOS save panel closed.
    fn shortened_by_gpui(name: &str) -> String {
        match name.split('.').collect::<Vec<_>>()[..] {
            [stem, second, third] if second.starts_with(third) => format!("{stem}.{second}"),
            _ => name.to_owned(),
        }
    }

    #[test]
    fn save_panel_names_that_gpui_shortens_are_recognized_and_not_suggested_426() {
        for name in ["notes.md.md", "notes.md.m", "notes.md.", "chat 1.10.1"] {
            let shortened = shortened_by_gpui(name);
            assert_ne!(shortened, name);
            assert!(super::save_panel_may_have_shortened(shortened.as_ref()));
        }
        for name in ["notes", "notes.v2.md", "a.b.c.md"] {
            assert_eq!(shortened_by_gpui(name), name);
            assert!(!super::save_panel_may_have_shortened(name.as_ref()));
        }
        for (name, suggested) in [
            ("notes.md", "notes.md"),
            ("notes.v2.md", "notes.v2.md"),
            ("notes.md.md", "notes.md"),
            ("notes.mdraft.md", "notes-mdraft.md"),
        ] {
            assert_eq!(super::name_kept_by_save_panel(name), suggested);
            assert_eq!(shortened_by_gpui(suggested), suggested);
        }
    }

    #[gpui_kit::test]
    fn picker_that_cannot_open_reports_an_error_and_keeps_the_path(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let mut content = None;
        let handle = cx.open_window(gpui_kit::size(px(1000.), px(700.)), |window, cx| {
            let view = cx.new(|cx| {
                ShaleRootView::with_state(ShaleUiState::default(), Arc::new(|_| {}), window, cx)
            });
            content = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = content.expect("root view constructed");

        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |this, cx| {
                let input = this.ensure_import_path_input(window, cx);
                input.update(cx, |s, cx| s.set_value("/tmp/typed.json", window, cx));
                this.apply_picked_path(&input, Err("no file chooser portal"), window, cx);

                assert_eq!(input.read(cx).value().as_ref(), "/tmp/typed.json");
                let toast = this
                    .state
                    .notifications
                    .iter()
                    .find(|n| n.title == "Could not open file picker")
                    .expect("the failure must be reported");
                assert_eq!(toast.level, NotificationLevel::Error);
                assert!(toast.message.contains("no file chooser portal"));
            });
        })
        .unwrap();
    }
}

#[cfg(test)]
mod mcp_form_tests {
    use super::*;

    #[test]
    fn split_mcp_args_handles_whitespace_and_quotes() {
        assert_eq!(
            split_mcp_args("-y @modelcontextprotocol/server-filesystem '/tmp/my dir'"),
            vec![
                "-y",
                "@modelcontextprotocol/server-filesystem",
                "/tmp/my dir"
            ]
        );
        assert_eq!(
            split_mcp_args("npx \"--flag=hello world\""),
            vec!["npx", "--flag=hello world"]
        );
    }

    #[test]
    fn join_mcp_args_round_trips_spaces_quotes_and_windows_paths() {
        let cases = vec![
            vec![
                "-y".to_owned(),
                "@modelcontextprotocol/server-filesystem".to_owned(),
                "/tmp/my dir".to_owned(),
            ],
            vec![
                r"C:\Program Files\nodejs\npx.cmd".to_owned(),
                "--name=O'Brien".to_owned(),
                r#"--msg="hello world""#.to_owned(),
                r#"both'single"and"double"#.to_owned(),
                String::new(),
            ],
        ];
        for tokens in cases {
            let joined = join_mcp_args(&tokens);
            assert_eq!(
                split_mcp_args(&joined),
                tokens,
                "round-trip failed for joined={joined:?}"
            );
        }

        // Command with spaces & backslashes also round-trips cleanly via quote_mcp_arg.
        let win_cmd = r"C:\Program Files\nodejs\npx.cmd";
        assert_eq!(split_mcp_args(&quote_mcp_arg(win_cmd)), vec![win_cmd]);
    }

    #[test]
    fn slugify_mcp_server_id_deduplicates_collisions() {
        let existing = vec![(
            McpServerConfig {
                id: "memory".into(),
                name: "Memory".into(),
                transport: McpTransport::Stdio {
                    command: "npx".into(),
                    args: vec![],
                    env: BTreeMap::new(),
                },
                enabled: true,
                tool_timeout_secs: None,
            },
            shale_core::McpServerStatus::Disconnected,
        )];
        assert_eq!(slugify_mcp_server_id("Memory", &existing), "memory-2");
        assert_eq!(slugify_mcp_server_id("!!!", &existing), "mcp-server");
    }

    #[test]
    fn mcp_placeholders_match_transport_mode() {
        let stdio_target = mcp_target_placeholder(McpFormTransport::Stdio);
        let http_target = mcp_target_placeholder(McpFormTransport::Http);
        assert!(stdio_target.contains("npx"));
        assert!(!stdio_target.contains("https://"));
        assert!(http_target.contains("https://"));
        assert!(!http_target.contains("npx"));

        let stdio_key = mcp_secret_key_placeholder(McpFormTransport::Stdio);
        let http_key = mcp_secret_key_placeholder(McpFormTransport::Http);
        assert!(stdio_key.contains("ENV_KEY"));
        assert!(!stdio_key.contains("Header"));
        assert!(http_key.contains("Header-Name"));
        assert!(!http_key.contains("ENV_KEY"));
    }
}

#[cfg(test)]
mod rss_telemetry_visibility_tests {
    use super::*;
    use gpui_kit::component::Root;
    use gpui_kit::{TestAppContext, WindowVisibility, size};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn open_test_view(
        cx: &mut TestAppContext,
        state: ShaleUiState,
        width: f32,
        visibility_log: Arc<Mutex<Vec<bool>>>,
    ) -> (gpui_kit::WindowHandle<Root>, Entity<ShaleRootView>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::register_keybindings(cx);
        });
        let cb: RssVisibilityCallback = Arc::new(move |visible| {
            visibility_log.lock().unwrap().push(visible);
        });
        let mut mounted = None;
        let handle = cx.open_window(size(px(width), px(900.)), |window, cx| {
            let view = cx.new(|cx| {
                ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx)
                    .with_rss_visibility_callback(cb)
            });
            mounted = Some(view.clone());
            Root::new(view, window, cx)
        });
        (handle, mounted.expect("root view mounted"))
    }

    #[gpui_kit::test]
    fn inactive_hidden_or_disabled_perf_chip_triggers_zero_rss_notifies(cx: &mut TestAppContext) {
        let visibility_log = Arc::new(Mutex::new(Vec::new()));
        let (handle, view) =
            open_test_view(cx, ShaleUiState::default(), 1440.0, visibility_log.clone());

        let notify_count = Arc::new(AtomicUsize::new(0));
        let notify_counter = Arc::clone(&notify_count);
        let _obs = cx.update(|cx| {
            cx.observe(&view, move |_, _| {
                notify_counter.fetch_add(1, Ordering::SeqCst);
            })
        });

        // Activate window while perf chip is OFF (default).
        cx.update_window(handle.into(), |_, window, _| {
            window.activate_window();
        })
        .unwrap();
        cx.run_until_parked();

        notify_count.store(0, Ordering::SeqCst);
        cx.update_window(handle.into(), |_, window, cx| {
            assert!(window.is_window_active());
            assert!(!view.read(cx).is_live_rss_visible(window));
            let notified = view.update(cx, |v, cx| v.apply_rss_mb_if_visible(64.0, window, cx));
            assert!(!notified);
            assert_eq!(view.read(cx).state().perf.rss_mb, 0.0);
        })
        .unwrap();
        assert_eq!(
            notify_count.load(Ordering::SeqCst),
            0,
            "RSS update with perf chip disabled must never invoke cx.notify()"
        );
        assert!(visibility_log.lock().unwrap().is_empty());

        // Enable perf chip while window is active & visible -> callback sees true, RSS updates trigger notify.
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| v.set_show_perf_chip(true, window, cx));
            assert!(view.read(cx).is_live_rss_visible(window));
        })
        .unwrap();
        assert_eq!(*visibility_log.lock().unwrap(), vec![true]);

        notify_count.store(0, Ordering::SeqCst);
        cx.update_window(handle.into(), |_, window, cx| {
            // Delta >= 0.1 MiB updates state and notifies once.
            assert!(view.update(cx, |v, cx| v.apply_rss_mb_if_visible(64.5, window, cx)));
            assert!((view.read(cx).state().perf.rss_mb - 64.5).abs() < 1e-4);
            // Sub-threshold delta (< 0.1 MiB) does not notify.
            assert!(!view.update(cx, |v, cx| v.apply_rss_mb_if_visible(64.54, window, cx)));
        })
        .unwrap();
        assert_eq!(notify_count.load(Ordering::SeqCst), 1);

        // Hide / minimize window -> visibility callback receives false, RSS updates produce 0 notifies.
        cx.simulate_window_visibility_change(handle.into(), WindowVisibility::Hidden);
        assert_eq!(*visibility_log.lock().unwrap(), vec![true, false]);

        notify_count.store(0, Ordering::SeqCst);
        cx.update_window(handle.into(), |_, window, cx| {
            assert!(!view.read(cx).is_live_rss_visible(window));
            assert!(!view.update(cx, |v, cx| v.apply_rss_mb_if_visible(92.0, window, cx)));
            assert!((view.read(cx).state().perf.rss_mb - 64.5).abs() < 1e-4);
        })
        .unwrap();
        assert_eq!(
            notify_count.load(Ordering::SeqCst),
            0,
            "hidden/minimized window must receive zero cx.notify() wakeups from RSS updates"
        );

        // Restore window visibility -> callback receives true, RSS updates resume cleanly.
        cx.simulate_window_visibility_change(handle.into(), WindowVisibility::Visible);
        assert_eq!(*visibility_log.lock().unwrap(), vec![true, false, true]);

        cx.update_window(handle.into(), |_, window, cx| {
            assert!(view.update(cx, |v, cx| v.apply_rss_mb_if_visible(92.0, window, cx)));
            assert!((view.read(cx).state().perf.rss_mb - 92.0).abs() < 1e-4);
        })
        .unwrap();
        assert_eq!(notify_count.load(Ordering::SeqCst), 1);

        // Resize below ultra-compact titlebar width (perf chip hidden) -> pauses RSS updates.
        cx.simulate_window_resize(handle.into(), size(px(900.), px(900.)));
        assert_eq!(
            *visibility_log.lock().unwrap(),
            vec![true, false, true, false]
        );

        notify_count.store(0, Ordering::SeqCst);
        cx.update_window(handle.into(), |_, window, cx| {
            assert!(!view.read(cx).is_live_rss_visible(window));
            assert!(!view.update(cx, |v, cx| v.apply_rss_mb_if_visible(110.0, window, cx)));
        })
        .unwrap();
        assert_eq!(notify_count.load(Ordering::SeqCst), 0);

        // Widen back above breakpoint -> resumes.
        cx.simulate_window_resize(handle.into(), size(px(1200.), px(900.)));
        assert_eq!(
            *visibility_log.lock().unwrap(),
            vec![true, false, true, false, true]
        );

        // Open and focus a second window -> primary window loses OS focus -> pauses RSS updates.
        let secondary_log = Arc::new(Mutex::new(Vec::new()));
        let (handle2, _view2) = open_test_view(cx, ShaleUiState::default(), 1200.0, secondary_log);
        cx.update_window(handle2.into(), |_, window, _| {
            window.activate_window();
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            *visibility_log.lock().unwrap(),
            vec![true, false, true, false, true, false]
        );

        notify_count.store(0, Ordering::SeqCst);
        cx.update_window(handle.into(), |_, window, cx| {
            assert!(!view.read(cx).is_live_rss_visible(window));
            assert!(!view.update(cx, |v, cx| v.apply_rss_mb_if_visible(128.0, window, cx)));
        })
        .unwrap();
        assert_eq!(
            notify_count.load(Ordering::SeqCst),
            0,
            "unfocused window must receive zero cx.notify() wakeups from RSS updates"
        );
    }

    /// Delivers simulated frames until none is requested, returning how many ran.
    /// Stops at a limit, because a running sampler requests the next frame every time.
    fn frames_until_idle(
        handle: gpui_kit::WindowHandle<Root>,
        limit: usize,
        cx: &mut TestAppContext,
    ) -> usize {
        cx.update_window(handle.into(), |_, window, cx| {
            (0..limit)
                .take_while(|_| window.simulate_next_frame(cx) > 0)
                .count()
        })
        .unwrap()
    }

    #[gpui_kit::test]
    fn frame_sampler_requests_no_frames_while_unfocused_or_hidden(cx: &mut TestAppContext) {
        const LIMIT: usize = 20;
        let mut state = ShaleUiState::default();
        state.show_perf_chip = true;
        let (handle, view) = open_test_view(cx, state, 1440.0, Arc::default());
        let (other, _other_view) =
            open_test_view(cx, ShaleUiState::default(), 1440.0, Arc::default());
        let focus = |window: gpui_kit::WindowHandle<Root>, cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, _| window.activate_window())
                .unwrap();
            cx.run_until_parked();
        };
        let frame_requested = |cx: &mut TestAppContext| {
            cx.update_window(handle.into(), |_, window, cx| {
                window.simulate_next_frame(cx) > 0
            })
            .unwrap()
        };

        focus(handle, cx);
        assert!(frame_requested(cx), "a focused chip measures frames");
        cx.update_window(handle.into(), |_, _, cx| {
            view.update(cx, |view, cx| {
                let start = std::time::Instant::now();
                view.record_frame_timestamp(start, cx);
                view.record_frame_timestamp(start + Duration::from_micros(16_667), cx);
                assert!(view.state().perf.fps.is_some());
            });
        })
        .unwrap();

        // Visible, but another window has the focus: at most the frame already requested runs.
        focus(other, cx);
        assert!(frames_until_idle(handle, LIMIT, cx) <= 1);
        assert_eq!(frames_until_idle(handle, LIMIT, cx), 0);
        cx.read(|cx| assert_eq!(view.read(cx).state().perf.fps, None));

        focus(handle, cx);
        assert!(frame_requested(cx), "measuring resumes with the focus");

        cx.simulate_window_visibility_change(handle.into(), WindowVisibility::Hidden);
        assert!(frames_until_idle(handle, LIMIT, cx) <= 1);
        assert_eq!(frames_until_idle(handle, LIMIT, cx), 0);
    }

    #[gpui_kit::test]
    fn standalone_quick_ask_window_never_activates_live_rss(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::register_keybindings(cx);
        });
        let visibility_log = Arc::new(Mutex::new(Vec::new()));
        let log_clone = Arc::clone(&visibility_log);
        let cb: RssVisibilityCallback = Arc::new(move |visible| {
            log_clone.lock().unwrap().push(visible);
        });

        let mut mounted = None;
        let handle = cx.open_window(size(px(1200.), px(420.)), |window, cx| {
            let mut state = ShaleUiState::default();
            state.show_perf_chip = true;
            let view = cx.new(|cx| {
                ShaleRootView::quick_ask_window(state, Arc::new(|_| {}), window, cx)
                    .with_rss_visibility_callback(cb)
            });
            mounted = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = mounted.expect("quick ask view mounted");

        cx.update_window(handle.into(), |_, window, _| {
            window.activate_window();
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            assert!(window.is_window_active());
            assert!(!view.read(cx).is_live_rss_visible(window));
            assert!(!view.update(cx, |v, cx| v.apply_rss_mb_if_visible(75.0, window, cx)));
        })
        .unwrap();
        assert!(visibility_log.lock().unwrap().is_empty());
    }
}
