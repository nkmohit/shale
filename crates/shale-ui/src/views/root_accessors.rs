//! Read access to the widgets and the state of the root view.

use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::slider::SliderState;
use gpui_kit::{Entity, ListState, ScrollHandle, UniformListScrollHandle};
use shale_core::{ProviderId, ProviderKind};

use crate::state::ShaleUiState;

use super::{McpFormTransport, ShaleRootView};

impl ShaleRootView {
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

    /// Number of MCP tool images decoded and ready to paint on this view.
    #[must_use]
    pub fn ready_tool_image_count(&self) -> usize {
        self.tool_image_cache
            .try_borrow()
            .map_or(0, |cache| cache.ready_count())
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

    /// Returns the Sidebar inline tag [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn tag_input(&self) -> &Entity<InputState> {
        self.tag_input
            .as_ref()
            .expect("tag_input is initialized when tagging a sidebar conversation")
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
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn sync_folder_input(&self) -> &Entity<InputState> {
        self.sync_folder_input
            .as_ref()
            .expect("sync_folder_input is initialized when Settings → Data is opened")
    }

    /// Returns the masked sync passphrase [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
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

    /// Returns the Settings -> Presets fallback model [`InputState`] entity.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn new_preset_fallback_model_input(&self) -> &Entity<InputState> {
        &self
            .preset_editor_inputs
            .as_ref()
            .expect("preset_editor_inputs are initialized when Settings → Presets is opened")
            .fallback_model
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
        self.streaming_text_view = None;
        &mut self.state
    }
}
