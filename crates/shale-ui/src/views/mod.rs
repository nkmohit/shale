//! Root GPUI workspace view (`ShaleRootView`) coordinating all modes, panels, overlays, and inputs.

mod approval_args;
mod arena;
mod artifact_pane;
mod composer;
mod empty_state;
mod inspector;
pub mod overlays;
mod quick_ask;
pub mod rich_blocks;
mod root_accessors;
mod root_actions;
mod root_attachments;
mod root_events;
mod root_forms;
mod root_inputs;
mod root_keyboard;
mod root_layout;
mod root_mcp;
mod root_overlays;
mod root_preferences;
mod settings;
mod sidebar;
pub mod thread;
mod titlebar;
mod toast;
pub mod tool_output_preview;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::slider::SliderState;
use gpui_kit::{Context, Entity, FocusHandle, ListState, ScrollHandle, Subscription, Task, Window};
use shale_core::{
    AppCommand, ConversationId, FolderId, PresetId, PromptCategory, PromptTemplate, PromptVariable,
    ProviderId, ProviderKind, ReasoningEffort,
};

use crate::state::{CommandCallback, FrameTimingTracker, ShaleUiState};

/// Callback invoked when the user requests opening a new independent workspace window
/// (optionally focused on a specific conversation).
pub type NewWindowCallback = Arc<dyn Fn(Option<ConversationId>) + Send + Sync>;

/// Returns a persistent, keyed [`FocusHandle`] for custom interactive controls so they participate
/// in Tab focus traversal and keyboard activation (`Enter` / `Space`).
pub(crate) fn keyed_focus_handle(
    id: impl Into<gpui_kit::ElementId>,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) -> FocusHandle {
    window
        .use_keyed_state(id.into(), cx, |_, cx| cx.focus_handle())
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

/// External AI tools supported for direct one-click MCP config import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpExternalImportSource {
    ClaudeDesktop,
    Cursor,
    VsCode,
    Zed,
}

/// A single key + masked-value secret row in the `Settings → MCP Servers` add/edit form.
pub(crate) struct McpSecretRowInput {
    pub(crate) key_input: Entity<InputState>,
    pub(crate) value_input: Entity<InputState>,
}

/// Tracks when the virtualized sidebar [`ListState`] needs a structural reset, count splice, or height remeasure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SidebarListSyncKey {
    pub(crate) cache_rebuilds: u64,
    pub(crate) row_count: usize,
    pub(crate) search_query: String,
    pub(crate) compact_density: bool,
    pub(crate) active_thread_menu_id: Option<ConversationId>,
    pub(crate) renaming_conversation_id: Option<ConversationId>,
    pub(crate) renaming_folder_id: Option<FolderId>,
}

/// Root application view mounted inside the main Shale window (or standalone Quick Ask window).
/// Active inline template variable fill session inside the Composer card.
pub(crate) struct ActivePromptVarFill {
    pub(crate) template: PromptTemplate,
    pub(crate) variables: Vec<PromptVariable>,
    pub(crate) inputs: Vec<Entity<InputState>>,
}

/// Root GPUI workspace view.
pub struct ShaleRootView {
    pub state: ShaleUiState,
    on_command: CommandCallback,
    on_new_window: Option<NewWindowCallback>,
    focus_handle: FocusHandle,
    quick_ask_previous_focus: Option<FocusHandle>,
    pub(crate) sidebar_list_focus: FocusHandle,
    pub(crate) thread_focus: FocusHandle,
    pub(crate) inspector_focus: FocusHandle,
    pane_cycle_index: usize,
    pub(crate) sidebar_list_state: ListState,
    pub(crate) sidebar_list_sync_key: SidebarListSyncKey,
    pub(crate) scroller: Entity<MessageScrollerState>,
    pub(crate) arena_scroll_handles: Vec<ScrollHandle>,
    arena_last_offsets: Vec<f32>,
    arena_sync_in_progress: bool,
    pub(crate) arena_entrance_generation: u64,
    pub(crate) sidebar_search_input: Entity<InputState>,
    pub(crate) new_folder_input: Entity<InputState>,
    pub(crate) rename_input: Entity<InputState>,
    pub(crate) composer_input: Entity<TextareaState>,
    pub(crate) active_prompt_vars: Option<ActivePromptVarFill>,
    pub(crate) arena_composer_input: Entity<TextareaState>,
    pub(crate) quick_ask_input: Entity<InputState>,
    pub(crate) palette_input: Entity<InputState>,
    pub(crate) model_picker_input: Entity<InputState>,
    pub(crate) global_search_input: Entity<InputState>,
    pub(crate) in_chat_find_input: Entity<InputState>,
    pub(crate) zed_theme_input: Entity<TextareaState>,
    pub(crate) max_tokens_input: Entity<InputState>,
    pub(crate) inspector_system_prompt_input: Entity<TextareaState>,
    pub(crate) temp_slider: Entity<SliderState>,
    pub(crate) top_p_slider: Entity<SliderState>,
    pub(crate) provider_key_inputs: HashMap<ProviderId, Entity<InputState>>,
    pub(crate) provider_url_inputs: HashMap<ProviderId, Entity<InputState>>,
    pub(crate) knowledge_folder_input: Entity<InputState>,
    pub(crate) knowledge_embed_endpoint_input: Entity<InputState>,
    pub(crate) knowledge_embed_model_input: Entity<InputState>,
    pub(crate) import_path_input: Entity<InputState>,
    pub(crate) external_config_path_input: Entity<InputState>,
    pub(crate) export_path_input: Entity<InputState>,
    pub(crate) monthly_budget_input: Entity<InputState>,
    pub(crate) editing_preset_id: Option<PresetId>,
    pub(crate) new_preset_name_input: Entity<InputState>,
    pub(crate) new_preset_desc_input: Entity<InputState>,
    pub(crate) new_preset_icon_input: Entity<InputState>,
    pub(crate) new_preset_model_input: Entity<InputState>,
    pub(crate) new_preset_temp_input: Entity<InputState>,
    pub(crate) new_preset_top_p_input: Entity<InputState>,
    pub(crate) new_preset_max_tokens_input: Entity<InputState>,
    pub(crate) new_preset_prompt_input: Entity<TextareaState>,
    pub(crate) preset_editor_hotkey_slot: Option<u8>,
    pub(crate) preset_editor_provider: Option<ProviderKind>,
    pub(crate) preset_editor_reasoning_effort: Option<ReasoningEffort>,
    pub(crate) preset_editor_mcp_servers: Vec<String>,
    pub(crate) editing_prompt_id: Option<String>,
    pub(crate) prompt_cmd_input: Entity<InputState>,
    pub(crate) prompt_title_input: Entity<InputState>,
    pub(crate) prompt_desc_input: Entity<InputState>,
    pub(crate) prompt_body_input: Entity<TextareaState>,
    pub(crate) prompt_editor_category: PromptCategory,
    pub(crate) prompt_editor_is_global: bool,
    pub(crate) prompt_json_io_input: Entity<TextareaState>,
    pub(crate) new_mcp_name_input: Entity<InputState>,
    pub(crate) new_mcp_cmd_input: Entity<InputState>,
    pub(crate) new_mcp_args_input: Entity<InputState>,
    pub(crate) new_mcp_timeout_input: Entity<InputState>,
    pub(crate) mcp_secret_rows: Vec<McpSecretRowInput>,
    pub(crate) mcp_form_transport: McpFormTransport,
    pub(crate) editing_mcp_server_id: Option<String>,
    /// Last argument previews, so a frame does not rebuild a 256 KiB payload.
    approval_preview_cache: RefCell<approval_args::ApprovalPreviewCache>,
    /// Bounded cache of capped tool-output previews (`SharedString` / `Arc<str>`),
    /// avoiding multi-KB clones on collapsed or repeated expanded frames.
    tool_output_preview_cache: RefCell<tool_output_preview::ToolOutputPreviewCache>,
    /// Bounded cache of memoized Arena Myers diffs and aligned row counts.
    arena_diff_cache: RefCell<arena::ArenaDiffCache>,
    /// Bounded cache of decoded composer attachment preview snippets (`SharedString`).
    composer_attachment_preview_cache: RefCell<composer::ComposerAttachmentPreviewCache>,
    /// Rolling GPUI frame-interval tracker driving the titlebar perf chip when enabled.
    frame_timing: FrameTimingTracker,
    /// Whether an `on_next_frame` sampling chain is currently active.
    frame_sampler_scheduled: bool,
    /// Monotonic generation token that invalidates stale in-flight `on_next_frame` callbacks.
    frame_sampler_generation: u64,
    /// Active GPUI timer driving toast auto-dismiss countdowns (idle when no toasts expire).
    toast_timer_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Drop for ShaleRootView {
    fn drop(&mut self) {
        if self.state.quick_ask.is_streaming || self.state.quick_ask.active_request_id.is_some() {
            let request_id = self.state.quick_ask.active_request_id.take();
            self.state.quick_ask.is_streaming = false;
            (self.on_command)(AppCommand::CancelQuickAsk { request_id });
        }
    }
}

impl ShaleRootView {
    /// Creates a new root view with default empty state and a no-op command sink.
    #[must_use]
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_state(ShaleUiState::default(), Arc::new(|_| {}), window, cx)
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
        let view = Self::with_state(state, on_command, window, cx);
        view.quick_ask_input
            .update(cx, |input, cx| input.focus(window, cx));
        view
    }
}
