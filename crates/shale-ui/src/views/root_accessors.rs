//! Public widget/input entity accessors and state handles on [`ShaleRootView`].

use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::slider::SliderState;
use gpui_kit::{Entity, ListState, ScrollHandle};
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

    /// Returns the Sidebar `+ Folder` [`InputState`] entity.
    #[must_use]
    pub fn new_folder_input(&self) -> &Entity<InputState> {
        &self.new_folder_input
    }

    /// Returns the Sidebar inline rename [`InputState`] entity.
    #[must_use]
    pub fn rename_input(&self) -> &Entity<InputState> {
        &self.rename_input
    }

    /// Returns the Knowledge Base add-folder [`InputState`] entity.
    #[must_use]
    pub fn knowledge_folder_input(&self) -> &Entity<InputState> {
        &self.knowledge_folder_input
    }

    /// Returns the Universal Auto-Import path [`InputState`] entity.
    #[must_use]
    pub fn import_path_input(&self) -> &Entity<InputState> {
        &self.import_path_input
    }

    /// Returns the External IDE/App Config path [`InputState`] entity.
    #[must_use]
    pub fn external_config_path_input(&self) -> &Entity<InputState> {
        &self.external_config_path_input
    }

    /// Returns the custom export path [`InputState`] entity.
    #[must_use]
    pub fn export_path_input(&self) -> &Entity<InputState> {
        &self.export_path_input
    }

    /// Returns the monthly USD budget [`InputState`] entity.
    #[must_use]
    pub fn monthly_budget_input(&self) -> &Entity<InputState> {
        &self.monthly_budget_input
    }

    /// Returns the custom preset name [`InputState`] entity.
    #[must_use]
    pub fn new_preset_name_input(&self) -> &Entity<InputState> {
        &self.new_preset_name_input
    }

    /// Returns the custom preset prompt [`TextareaState`] entity.
    #[must_use]
    pub fn new_preset_prompt_input(&self) -> &Entity<TextareaState> {
        &self.new_preset_prompt_input
    }

    /// Returns the new MCP server name [`InputState`] entity.
    #[must_use]
    pub fn new_mcp_name_input(&self) -> &Entity<InputState> {
        &self.new_mcp_name_input
    }

    /// Returns the new MCP server command/URL [`InputState`] entity.
    #[must_use]
    pub fn new_mcp_cmd_input(&self) -> &Entity<InputState> {
        &self.new_mcp_cmd_input
    }

    /// Returns the MCP server stdio arguments [`InputState`] entity.
    #[must_use]
    pub fn new_mcp_args_input(&self) -> &Entity<InputState> {
        &self.new_mcp_args_input
    }

    /// Returns the MCP server tool timeout [`InputState`] entity.
    #[must_use]
    pub fn new_mcp_timeout_input(&self) -> &Entity<InputState> {
        &self.new_mcp_timeout_input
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
    pub fn max_tokens_input(&self) -> &Entity<InputState> {
        &self.max_tokens_input
    }

    /// Returns the Inspector inline system prompt [`TextareaState`] entity.
    #[must_use]
    pub fn inspector_system_prompt_input(&self) -> &Entity<TextareaState> {
        &self.inspector_system_prompt_input
    }

    /// Returns the Settings -> Prompts command slug [`InputState`] entity.
    #[must_use]
    pub fn prompt_cmd_input(&self) -> &Entity<InputState> {
        &self.prompt_cmd_input
    }

    /// Returns the Settings -> Prompts title [`InputState`] entity.
    #[must_use]
    pub fn prompt_title_input(&self) -> &Entity<InputState> {
        &self.prompt_title_input
    }

    /// Returns the Settings -> Prompts template body [`TextareaState`] entity.
    #[must_use]
    pub fn prompt_body_input(&self) -> &Entity<TextareaState> {
        &self.prompt_body_input
    }

    /// Returns the Settings -> Prompts JSON import/export [`TextareaState`] entity.
    #[must_use]
    pub fn prompt_json_io_input(&self) -> &Entity<TextareaState> {
        &self.prompt_json_io_input
    }

    /// Returns the ID of the prompt template currently being edited in Settings -> Prompts, if any.
    #[must_use]
    pub fn editing_prompt_id(&self) -> Option<&str> {
        self.editing_prompt_id.as_deref()
    }

    /// Returns the Settings -> Presets temperature [`InputState`] entity.
    #[must_use]
    pub fn new_preset_temp_input(&self) -> &Entity<InputState> {
        &self.new_preset_temp_input
    }

    /// Returns the active Composer inline template variable [`InputState`] entities, if open.
    #[must_use]
    pub fn active_prompt_var_inputs(&self) -> Vec<Entity<InputState>> {
        self.active_prompt_vars
            .as_ref()
            .map(|active| active.inputs.clone())
            .unwrap_or_default()
    }

    /// Returns the Arena composer [`TextareaState`] entity.
    #[must_use]
    pub fn arena_composer_input(&self) -> &Entity<TextareaState> {
        &self.arena_composer_input
    }

    /// Returns the Zed theme JSON [`TextareaState`] entity in Settings -> Appearance.
    #[must_use]
    pub fn zed_theme_input(&self) -> &Entity<TextareaState> {
        &self.zed_theme_input
    }

    /// Returns the main chat composer [`TextareaState`] entity.
    #[must_use]
    pub fn composer_input(&self) -> &Entity<TextareaState> {
        &self.composer_input
    }

    /// Returns the Quick Ask [`InputState`] entity.
    #[must_use]
    pub fn quick_ask_input(&self) -> &Entity<InputState> {
        &self.quick_ask_input
    }

    /// Returns the Command Palette [`InputState`] entity.
    #[must_use]
    pub fn palette_input(&self) -> &Entity<InputState> {
        &self.palette_input
    }

    /// Returns the Model Picker search [`InputState`] entity.
    #[must_use]
    pub fn model_picker_input(&self) -> &Entity<InputState> {
        &self.model_picker_input
    }

    /// Returns the In-Chat Find [`InputState`] entity.
    #[must_use]
    pub fn in_chat_find_input(&self) -> &Entity<InputState> {
        &self.in_chat_find_input
    }

    /// Returns a read-only reference to the current [`ShaleUiState`].
    #[must_use]
    pub fn state(&self) -> &ShaleUiState {
        &self.state
    }

    /// Returns a mutable reference to the current [`ShaleUiState`].
    pub fn state_mut(&mut self) -> &mut ShaleUiState {
        &mut self.state
    }
}
