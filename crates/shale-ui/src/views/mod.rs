//! Root GPUI workspace view (`ShaleRootView`) coordinating all modes, panels, overlays, and inputs.

pub(crate) mod a11y;
pub mod activity;
mod answer_guard;
mod approval_args;
mod approval_keys;
mod arena;
mod arena_history;
mod arena_leaderboard;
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
mod inspector_request;
mod knowledge;
mod lazy_inputs;
mod library;
mod local_models;
mod mcp_context;
#[cfg(test)]
mod mcp_form_tests;
pub(crate) mod model_markdown;
mod notification_history;
mod open_confirm;
pub mod overlays;
#[cfg(test)]
mod path_picker_tests;
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
mod primary_selection;
mod provider_setup;
pub(crate) mod quick_ask;
mod rating;
#[cfg(test)]
mod redraw_tests;
pub mod rich_blocks;
mod root_accessors;
mod root_actions;
mod root_arena;
mod root_attachments;
mod root_conversations;
mod root_events;
mod root_files;
mod root_find;
mod root_forms;
mod root_inputs;
mod root_keyboard;
mod root_layout;
mod root_mcp;
mod root_mcp_args;
mod root_overlays;
mod root_preferences;
mod root_presets;
mod root_prompts;
mod root_providers;
mod root_quick_ask;
mod root_slash_commands;
mod root_telemetry;
mod root_tool_approvals;
#[cfg(test)]
mod rss_telemetry_visibility_tests;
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
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::VirtualListScrollHandle;
use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::slider::SliderState;
use gpui_kit::{
    Context, Entity, FocusHandle, Global, ListState, Pixels, ScrollHandle, Subscription, Task,
    UniformListScrollHandle, WeakFocusHandle, Window, px,
};
use shale_core::{
    AppCommand, ArenaSessionId, ConversationId, CoreEvent, ElicitationId, FolderId, MessageId,
    PresetId, PresetInstance, PromptCategory, ProviderId, ProviderKind, ReasoningEffort,
    SavePermission, ToolCallId,
};

pub use self::approval_keys::{KeyRepeatProbe, set_key_repeat_probe};
use self::lazy_inputs::{McpEditorInputs, PresetEditorInputs, PromptEditorInputs};
use self::mcp_context::ActivePromptVarFill;
use crate::bench_probe::NativeLatencyProbe;
use crate::state::{AppMode, CommandCallback, FrameTimingTracker, QuickAskState, ShaleUiState};
use crate::theme::UiFontScale;

pub use rating::save_open_rating_notes;

#[cfg(test)]
use root_files::{name_kept_by_save_panel, save_panel_may_have_shortened};

/// Callback invoked when the user requests opening a new independent workspace window
/// (optionally focused on a specific conversation).
pub type NewWindowCallback = Arc<dyn Fn(Option<ConversationId>) + Send + Sync>;

/// Callback invoked when a standalone Quick Ask window has saved a promoted chat
/// and asks the host to open or activate a workspace window for it before closing
/// the panel (`(quick_ask_window_id, conversation_id)`).
pub type PromoteQuickAskCallback = Arc<dyn Fn(gpui_kit::WindowId, ConversationId) + Send + Sync>;

/// Callback invoked whenever a window's live-RSS indicator visibility changes
/// (`true` when the window is focused, visible, wide enough for the titlebar perf chip,
/// and the performance chip is enabled; `false` otherwise or when dropped).
pub type RssVisibilityCallback = Arc<dyn Fn(bool) + Send + Sync>;

/// Callback invoked whenever the active in-app keybindings change so the global hotkey
/// daemon can refresh its conflict rules.
pub type InAppShortcutsCallback =
    Arc<dyn Fn(Vec<shale_core::shortcut::InAppShortcut>) + Send + Sync>;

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
    pub(crate) tagging_conversation_id: Option<ConversationId>,
    pub(crate) show_archived: bool,
    pub(crate) active_tag_filter: Option<String>,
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

/// A Quick Ask or Arena reply to store with its prompt in a new conversation.
struct PromotedAnswer {
    text: String,
    reasoning: Option<String>,
    status: shale_core::MessageStatus,
    usage: Option<shale_core::TokenUsage>,
    latency: Option<shale_core::ResponseLatency>,
    pricing: Option<shale_core::ReplyPricing>,
}

/// Managed `TextViewState` for the actively streaming (or most recently finished) assistant
/// message on the active branch.
///
/// Feeding `CoreEvent::StreamDelta` directly into this entity lets the background Markdown
/// parser start immediately and notify the root view once the parsed update commits, avoiding
/// a wasted full-window redraw showing stale text before the delta reaches `TextView`.
/// Retaining the entity across `StreamFinished`/`StreamError` (while dropping its observer
/// once settled) prevents >4 KiB replies from flashing blank, losing selection, or jumping
/// scroll position on completion or `ContinueReply`.
pub(crate) struct ManagedStreamTextView {
    pub(crate) conversation_id: ConversationId,
    pub(crate) message_id: MessageId,
    pub(crate) state: Entity<gpui_kit::base::text::TextViewState>,
    /// Exact byte length of `msg.content` already fed into `state` on the plain path
    /// (and checked against `msg.content.len()` before mounting `state` in `message_row.rs`).
    pub(crate) synced_len: usize,
    /// True once the message entered rich-block mode; `state` stays alive as chunk 0 so
    /// long streaming replies never blank across the plain-to-rich transition.
    pub(crate) in_rich_mode: bool,
    /// True once `state` has been mounted in at least one rendered frame so style, actions,
    /// code highlighter, and stream-fade motion are attached.
    pub(crate) mounted_once: Cell<bool>,
    /// Expected chunk 0 byte length when waiting for a final in-flight background parse to
    /// commit after `StreamFinished`/`StreamError`; once reached, [`Self::observer`] drops.
    pub(crate) settle_chunk_len: Option<usize>,
    /// Filtered `TextViewState` observer active while streaming (or while a final background
    /// parse settles); `None` once finished and settled.
    pub(crate) observer: Option<Subscription>,
}

/// Root application view mounted inside the main Shale window (or standalone Quick Ask window).
pub struct ShaleRootView {
    pub state: ShaleUiState,
    on_command: CommandCallback,
    on_new_window: Option<NewWindowCallback>,
    on_promote_to_chat: Option<PromoteQuickAskCallback>,
    on_in_app_shortcuts_changed: Option<InAppShortcutsCallback>,
    focus_handle: FocusHandle,
    quick_ask_previous_focus: Option<FocusHandle>,
    /// Focus-trap container of the delete confirmation dialog.
    delete_confirm_focus: FocusHandle,
    delete_confirm_cancel_focus: FocusHandle,
    delete_confirm_previous_focus: Option<FocusHandle>,
    /// Focus-trap container and Cancel button of the URL/file open confirmation dialog.
    open_confirm_focus: FocusHandle,
    open_confirm_cancel_focus: FocusHandle,
    open_confirm_previous_focus: Option<FocusHandle>,
    /// Conversation that the standalone Quick Ask window is saving before it closes.
    standalone_save: Option<ConversationId>,
    /// Prevents invoking `on_promote_to_chat` twice if `ConversationLoaded` arrives again
    /// before the host closes the standalone panel.
    standalone_promote_dispatched: bool,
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
    pub(crate) streaming_text_view: Option<ManagedStreamTextView>,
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
    pub(crate) tag_input: Option<Entity<InputState>>,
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
    pub(crate) preset_editor_fallback: Vec<(shale_core::ProviderId, String)>,
    pub(crate) preset_editor_fallback_provider: Option<shale_core::ProviderId>,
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
    /// Bounded cache of sanitized, rasterized SVG artifact previews.
    svg_preview_cache: RefCell<artifact_pane::SvgPreviewCache>,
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
    /// Arena session and column whose copy button currently shows transient "Copied" feedback.
    arena_copied_column: Option<(ArenaSessionId, usize)>,
    /// Timer clearing [`Self::arena_copied_column`]; replaced on each copy.
    arena_copied_reset_task: Option<Task<()>>,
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

    /// Releases per-conversation view and thread-local render caches when switching
    /// away from or closing a conversation.
    fn clear_conversation_view_caches(&mut self, cx: &mut Context<Self>) {
        for image in self.attachment_cache.get_mut().clear() {
            cx.drop_image(image, None);
        }
        if let Ok(mut cache) = self.generated_image_cache.try_borrow_mut() {
            cache.clear_pending();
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
        self.streaming_text_view = None;
        rich_blocks::clear_rich_block_caches();
        artifact_pane::clear_highlight_cache();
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
