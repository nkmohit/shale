//! Lazily constructed secondary GPUI input entities for [`ShaleRootView`].
//!
//! Constructing `InputState` / `TextareaState` eagerly for every overlay,
//! inspector field, and Settings tab during `ShaleRootView::with_state`
//! allocates 50+ GPUI entities, `BlinkCursor`s, `DisplayMap`s, and 300+ window
//! subscriptions before the first frame paints. Each secondary surface is
//! instead materialized on first open, mode/tab switch, or render.

use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::{AppContext as _, Context, Entity, Window};

use crate::i18n::Translate as _;
use crate::state::{AppMode, McpBlankValue, SendMode, SettingsTab};
use crate::views::ShaleRootView;
use crate::views::voice::VoiceInputs;

use super::root_inputs::parse_max_tokens;
use super::root_mcp_args::mcp_target_placeholder;

/// Lazily initialized inputs for the `Settings → Presets` editor form.
pub(crate) struct PresetEditorInputs {
    pub(crate) name: Entity<InputState>,
    pub(crate) desc: Entity<InputState>,
    pub(crate) icon: Entity<InputState>,
    pub(crate) model: Entity<InputState>,
    pub(crate) temp: Entity<InputState>,
    pub(crate) top_p: Entity<InputState>,
    pub(crate) max_tokens: Entity<InputState>,
    pub(crate) prompt: Entity<TextareaState>,
}

/// Lazily initialized inputs for the `Settings → Prompts` editor & JSON IO form.
pub(crate) struct PromptEditorInputs {
    pub(crate) cmd: Entity<InputState>,
    pub(crate) title: Entity<InputState>,
    pub(crate) desc: Entity<InputState>,
    pub(crate) body: Entity<TextareaState>,
    pub(crate) json_io: Entity<TextareaState>,
}

/// Lazily initialized inputs for the `Settings → MCP Servers` add/edit form.
pub(crate) struct McpEditorInputs {
    pub(crate) name: Entity<InputState>,
    pub(crate) cmd: Entity<InputState>,
    pub(crate) args: Entity<InputState>,
    pub(crate) timeout: Entity<InputState>,
    pub(crate) client_id: Entity<InputState>,
}

impl ShaleRootView {
    /// Materializes every deferred input required by the currently visible
    /// mode, Settings tab, inspector panel, inline sidebar editor, or overlay.
    ///
    /// On a default Chat cold start (sidebar collapsed or open, inspector
    /// collapsed, no overlays or inline editors active), this performs zero
    /// allocations.
    pub(crate) fn ensure_visible_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.standalone_quick_ask || self.state.quick_ask_open {
            self.ensure_quick_ask_input(window, cx);
        }
        if self.state.standalone_quick_ask {
            return;
        }
        if self.state.creating_folder {
            self.ensure_new_folder_input(window, cx);
        }
        if self.state.renaming_folder_id.is_some() || self.state.renaming_conversation_id.is_some()
        {
            self.ensure_rename_input(window, cx);
        }
        if self.state.tagging_conversation_id.is_some() {
            self.ensure_tag_input(window, cx);
        }
        match self.state.mode {
            AppMode::Chat => {
                if self.state.in_chat_find_open {
                    self.ensure_in_chat_find_input(window, cx);
                }
                if !self.effective_inspector_collapsed(window) {
                    self.ensure_max_tokens_input(window, cx);
                    if self.state.inspector_system_prompt_open {
                        self.ensure_inspector_system_prompt_input(window, cx);
                    }
                }
            }
            AppMode::Arena => {
                self.ensure_arena_composer_input(window, cx);
            }
            AppMode::Settings => {
                self.ensure_settings_tab_inputs(self.state.settings_tab, window, cx);
            }
        }
        if self.state.command_palette_open {
            self.ensure_palette_input(window, cx);
        }
        if self.state.model_picker_target.is_some() {
            self.ensure_model_picker_input(window, cx);
        }
        if self.state.global_search_open {
            self.ensure_global_search_input(window, cx);
        }
    }

    /// Materializes the deferred inputs owned by `tab` in Settings mode.
    pub(crate) fn ensure_settings_tab_inputs(
        &mut self,
        tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match tab {
            SettingsTab::Providers => {
                self.ensure_provider_inputs(window, cx);
            }
            SettingsTab::Mcp => {
                self.ensure_mcp_editor_inputs(window, cx);
                self.ensure_web_search_url_input(window, cx);
                self.ensure_web_search_key_input(window, cx);
                self.ensure_external_config_path_input(window, cx);
            }
            SettingsTab::Appearance => {
                self.ensure_zed_theme_input(window, cx);
            }
            SettingsTab::UsageCost => {
                self.ensure_monthly_budget_input(window, cx);
            }
            SettingsTab::Presets => {
                self.ensure_preset_editor_inputs(window, cx);
            }
            SettingsTab::Prompts => {
                self.ensure_prompt_editor_inputs(window, cx);
            }
            SettingsTab::Data => {
                self.ensure_knowledge_folder_input(window, cx);
                self.ensure_knowledge_embed_endpoint_input(window, cx);
                self.ensure_knowledge_embed_model_input(window, cx);
                self.ensure_import_path_input(window, cx);
                self.ensure_sync_inputs(window, cx);
                self.ensure_external_config_path_input(window, cx);
                self.ensure_export_path_input(window, cx);
            }
            SettingsTab::General => {
                if self.voice_inputs.is_none() {
                    let inputs = VoiceInputs::new(&self.state.voice, window, cx);
                    self.voice_inputs = Some(inputs);
                }
            }
            SettingsTab::Keybindings => {}
        }
    }

    /// Creates the API key and base URL inputs that configured providers still lack.
    ///
    /// Runs on every render of the Providers tab, so it must never write to an existing input:
    /// that would discard text the user has typed but not saved.
    pub(crate) fn ensure_provider_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key_placeholder = self.state.provider_api_key_placeholder();
        for cfg in &self.state.providers {
            self.provider_key_inputs.entry(cfg.id).or_insert_with(|| {
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(key_placeholder)
                        .masked(true)
                })
            });
            self.provider_url_inputs.entry(cfg.id).or_insert_with(|| {
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(cfg.kind.default_base_url())
                        .default_value(cfg.base_url.clone())
                })
            });
            self.provider_price_inputs.entry(cfg.id).or_insert_with(|| {
                self.state.provider_price_texts(cfg).map(|text| {
                    cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder("Not set")
                            .default_value(text)
                    })
                })
            });
        }
    }

    pub(crate) fn ensure_new_folder_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.new_folder_input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(self.state.language.t("placeholder-folder-name"))
        });
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_new_folder(window, cx);
                }
            },
        ));
        self.new_folder_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_tag_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.tag_input {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Add tag..."));
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_add_tag(window, cx);
                }
            },
        ));
        self.tag_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_rename_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.rename_input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(self.state.language.t("placeholder-rename"))
        });
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_rename(window, cx);
                }
            },
        ));
        self.rename_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_arena_composer_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        if let Some(input) = &self.arena_composer_input {
            return input.clone();
        }
        let enter_sends = self.state.send_mode == SendMode::EnterSends;
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(self.state.language.t("placeholder-arena-composer"))
                .auto_grow(1, 4)
                .soft_wrap(true)
                .submit_on_enter(enter_sends)
        });
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary, shift } = event {
                    let should_send = match this.state.send_mode {
                        SendMode::EnterSends => *secondary || !*shift,
                        SendMode::ModEnterSends => *secondary,
                    };
                    if should_send {
                        this.submit_arena(window, cx);
                    }
                }
            },
        ));
        self.arena_composer_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_quick_ask_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.quick_ask_input {
            return input.clone();
        }
        let qa_default = self.state.quick_ask.prompt.clone();
        let input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder(self.state.language.t("placeholder-quick-ask"));
            if !qa_default.is_empty() {
                s = s.default_value(qa_default);
            }
            s
        });
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let live = state.read(cx).value().to_string();
                    this.apply_quick_ask_edit(live);
                    cx.notify();
                }
                InputEvent::PressEnter { secondary, shift } => {
                    // Cmd/Ctrl+Enter also dispatches `SendPrompt`, which has already promoted and
                    // closed Quick Ask by now. Promoting again would create a second chat.
                    if !this.state.quick_ask_open && !this.state.standalone_quick_ask {
                        return;
                    }
                    if *secondary {
                        this.promote_quick_ask(window, cx);
                    } else if *shift {
                        // `handle_capture_key_down` has already submitted for plain Enter.
                        // Submitting again here would send the prompt twice.
                        this.submit_quick_ask(window, cx);
                    }
                }
                _ => {}
            },
        ));
        self.quick_ask_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_folder_instructions_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        self.folder_instructions_input
            .get_or_insert_with(|| {
                cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .placeholder("What every chat in this folder should know...")
                        .auto_grow(4, 12)
                        .soft_wrap(true)
                })
            })
            .clone()
    }

    pub(crate) fn ensure_palette_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.palette_input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(self.state.language.t("placeholder-palette"))
        });
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.state.command_palette_query = state.read(cx).value().to_string();
                    this.reset_palette_selection();
                    this.state.command_palette_no_match_feedback = false;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    if !this.state.command_palette_open {
                        return;
                    }
                    this.execute_selected_palette_entry(window, cx);
                }
                _ => {}
            },
        ));
        self.palette_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_model_picker_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.model_picker_input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(self.state.language.t("placeholder-model-filter"))
        });
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.state.model_picker_query = state.read(cx).value().to_string();
                    this.state.model_picker_selected = 0;
                    this.scroll_model_picker_to_top();
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    if this.state.model_picker_target.is_none() {
                        return;
                    }
                    this.apply_selected_model_picker_option(window, cx);
                }
                _ => {}
            },
        ));
        self.model_picker_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_global_search_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.global_search_input {
            return input.clone();
        }
        let search_default = self.state.search_query.clone();
        let input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder(self.state.language.t("placeholder-global-search"));
            if !search_default.is_empty() {
                s = s.default_value(search_default);
            }
            s
        });
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let query = state.read(cx).value().to_string();
                    let cmd = this.state.begin_global_search(query, 50);
                    this.emit_command(cmd);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    if !this.state.global_search_open {
                        return;
                    }
                    if !this.state.filtered_search_hits().is_empty() {
                        this.open_selected_global_search_hit(window, cx);
                    } else {
                        let query = state.read(cx).value().to_string();
                        let cmd = this.state.begin_global_search(query, 50);
                        this.emit_command(cmd);
                        cx.notify();
                    }
                }
                _ => {}
            },
        ));
        self.global_search_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_in_chat_find_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.in_chat_find_input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(self.state.language.t("placeholder-find"))
        });
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, state, event: &InputEvent, _, cx| match event {
                InputEvent::Change => {
                    let query = state.read(cx).value().to_string();
                    this.apply_in_chat_find_query_change(query, cx);
                    cx.notify();
                }
                InputEvent::PressEnter { shift, .. } => {
                    if *shift {
                        this.in_chat_find_prev(cx);
                    } else {
                        this.in_chat_find_next(cx);
                    }
                }
                _ => {}
            },
        ));
        self.in_chat_find_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_zed_theme_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        if let Some(input) = &self.zed_theme_input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(r##"{"name":"One","themes":[{"name":"One Dark","appearance":"dark","style":{"background":"#282c33"}}]}"##)
                .auto_grow(3, 8)
                .soft_wrap(true)
        });
        self.zed_theme_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_max_tokens_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.max_tokens_input {
            return input.clone();
        }
        let max_tok_str = self.max_tokens_text();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Default (model max)")
                .default_value(max_tok_str)
        });
        // An empty field means "not set"; anything that is not a positive number is left alone
        // while typing and rejected when the edit ends. Each valid step is queued, so "16" would
        // stay behind when "16,000" is typed. As soon as the text is invalid, the value from
        // before the edit is therefore queued again.
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, input, event: &InputEvent, window, cx| {
                let parsed = parse_max_tokens(&input.read(cx).value());
                let current = this.state.model_params.max_tokens;
                let limit = match parsed {
                    Some(limit) => {
                        if limit != current {
                            this.max_tokens_before_edit.get_or_insert(current);
                        }
                        limit
                    }
                    None => this.max_tokens_before_edit.take().unwrap_or(current),
                };
                if limit != current {
                    this.change_preference_after_pause(
                        shale_core::PreferenceChange::MaxTokens(limit),
                        cx,
                    );
                }
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.max_tokens_before_edit = None;
                    if parsed.is_none() {
                        this.warn_invalid_max_tokens(cx);
                        let stored = this.max_tokens_text();
                        input.update(cx, |input, cx| input.set_value(stored, window, cx));
                    }
                    this.send_preference_changes();
                }
                cx.notify();
            },
        ));
        self.max_tokens_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_inspector_system_prompt_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        if let Some(input) = &self.inspector_system_prompt_input {
            return input.clone();
        }
        let initial_sys_prompt = self.state.editable_system_prompt();
        let input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx)
                .placeholder("System prompt instructions for this thread...")
                .auto_grow(3, 8)
                .soft_wrap(true);
            if !initial_sys_prompt.is_empty() {
                s = s.default_value(initial_sys_prompt);
            }
            s
        });
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => {
                    this.sync_system_prompt_from_editor(cx);
                    cx.notify();
                }
                InputEvent::Blur => this.send_preference_changes(),
                _ => {}
            },
        ));
        self.inspector_system_prompt_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_monthly_budget_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.monthly_budget_input {
            return input.clone();
        }
        let budget_str = format!("{:.2}", self.state.monthly_budget_usd);
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("25.00")
                .default_value(budget_str)
        });
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    // Without the stored settings, the shown budget may be one that was refused,
                    // so Enter sends it again.
                    let retries = matches!(event, InputEvent::PressEnter { .. })
                        && !this.state.preference_states_before_hydration.is_empty();
                    if let Ok(parsed) = state.read(cx).value().trim().parse::<f64>()
                        && parsed.is_finite()
                        && parsed >= 0.0
                        && (retries || (this.state.monthly_budget_usd - parsed).abs() > 1e-6)
                    {
                        this.state.monthly_budget_usd = parsed;
                        this.persist_preferences();
                    }
                    cx.notify();
                }
            },
        ));
        self.monthly_budget_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_knowledge_folder_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.knowledge_folder_input {
            return input.clone();
        }
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("/path/to/docs or ./notes"));
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_add_knowledge_folder(window, cx);
                }
            },
        ));
        self.knowledge_folder_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_knowledge_embed_endpoint_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.knowledge_embed_endpoint_input {
            return input.clone();
        }
        let endpoint = self.state.knowledge_embeddings.endpoint_url.clone();
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("http://127.0.0.1:11434/v1");
            if !endpoint.is_empty() {
                input.set_value(endpoint, window, cx);
            }
            input
        });
        self.knowledge_embed_endpoint_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_knowledge_embed_model_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.knowledge_embed_model_input {
            return input.clone();
        }
        let model = self.state.knowledge_embeddings.model.clone();
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("nomic-embed-text");
            if !model.is_empty() {
                input.set_value(model, window, cx);
            }
            input
        });
        self.knowledge_embed_model_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_web_search_url_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.web_search_url_input {
            return input.clone();
        }
        let url = self.state.web_search.searxng_url.clone();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("http://127.0.0.1:8888")
                .default_value(url)
        });
        self.web_search_url_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_web_search_key_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.web_search_key_input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Enter API key")
                .masked(true)
        });
        self.web_search_key_input = Some(input.clone());
        input
    }

    /// The folder and passphrase fields of the sync card.
    pub(crate) fn ensure_sync_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<InputState>, Entity<InputState>) {
        let folder = self.sync_folder_input.get_or_insert_with(|| {
            cx.new(|cx| InputState::new(window, cx).placeholder("/path/to/Dropbox/Shale"))
        });
        let passphrase = self.sync_passphrase_input.get_or_insert_with(|| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Passphrase (12+ characters)")
                    .masked(true)
            })
        });
        (folder.clone(), passphrase.clone())
    }

    pub(crate) fn ensure_import_path_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.import_path_input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(
                "/path/to/export.json (ChatGPT, Claude, Cherry, Open WebUI, MD, JSONL)",
            )
        });
        self.import_path_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_external_config_path_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.external_config_path_input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("/path/to/claude_desktop_config.json or mcp.json")
        });
        self.external_config_path_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_export_path_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.export_path_input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Optional custom path (blank = safe Downloads/<title>.md)")
        });
        self.export_path_input = Some(input.clone());
        input
    }

    pub(crate) fn ensure_preset_editor_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &PresetEditorInputs {
        self.preset_editor_inputs
            .get_or_insert_with(|| PresetEditorInputs {
                name: cx.new(|cx| {
                    InputState::new(window, cx).placeholder("Preset name (e.g. SQL Architect)")
                }),
                desc: cx.new(|cx| {
                    InputState::new(window, cx).placeholder("Short description of this persona")
                }),
                icon: cx
                    .new(|cx| InputState::new(window, cx).placeholder("Icon (e.g. bot, terminal)")),
                model: cx.new(|cx| {
                    InputState::new(window, cx).placeholder("Default model ID (blank = current)")
                }),
                temp: cx.new(|cx| InputState::new(window, cx).placeholder("Temp (0.0–2.0)")),
                top_p: cx.new(|cx| InputState::new(window, cx).placeholder("Top-p (0.0–1.0)")),
                max_tokens: cx.new(|cx| InputState::new(window, cx).placeholder("Max tokens")),
                prompt: cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .placeholder("System prompt instructions...")
                        .auto_grow(2, 5)
                        .soft_wrap(true)
                }),
            })
    }

    pub(crate) fn ensure_prompt_editor_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &PromptEditorInputs {
        self.prompt_editor_inputs.get_or_insert_with(|| PromptEditorInputs {
            cmd: cx.new(|cx| {
                InputState::new(window, cx).placeholder("/slug (e.g. /pr-summary)")
            }),
            title: cx.new(|cx| {
                InputState::new(window, cx).placeholder("Title (e.g. PR Summary)")
            }),
            desc: cx.new(|cx| InputState::new(window, cx).placeholder("Short description")),
            body: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("Prompt template body. Use {{variable}} or {{variable|default=...}} (built-ins: {{clipboard}}, {{date}}, {{model}}, {{selection}}).")
                    .auto_grow(3, 7)
                    .soft_wrap(true)
            }),
            json_io: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("Paste an exported prompt library (JSON)…")
                    .auto_grow(3, 6)
                    .soft_wrap(true)
            }),
        })
    }

    #[expect(clippy::expect_used, reason = "the function itself creates them")]
    pub(crate) fn ensure_mcp_editor_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &McpEditorInputs {
        if self.mcp_editor_inputs.is_none() {
            let transport = self.mcp_form_transport;
            self.mcp_editor_inputs = Some(McpEditorInputs {
                name: cx
                    .new(|cx| InputState::new(window, cx).placeholder("Server name (e.g. sqlite)")),
                cmd: cx.new(|cx| {
                    InputState::new(window, cx).placeholder(mcp_target_placeholder(transport))
                }),
                args: cx.new(|cx| {
                    InputState::new(window, cx).placeholder(
                        "Arguments (optional, e.g. -y @modelcontextprotocol/server-memory)",
                    )
                }),
                timeout: cx
                    .new(|cx| InputState::new(window, cx).placeholder("Timeout (s, default 60)")),
                client_id: cx.new(|cx| InputState::new(window, cx).placeholder("OAuth client ID")),
            });
            // Whether a blank value keeps the saved secret depends on the target.
            if let Some(inputs) = &self.mcp_editor_inputs {
                for target_input in [&inputs.cmd, &inputs.args] {
                    self._subscriptions.push(cx.subscribe_in(
                        target_input,
                        window,
                        |this, _, event: &InputEvent, window, cx| {
                            if matches!(event, InputEvent::Change) {
                                this.sync_mcp_secret_value_placeholders(window, cx);
                                cx.notify();
                            }
                        },
                    ));
                }
            }
            if self.mcp_secret_rows.is_empty() {
                let placeholder = self.state.mcp_secret_value_placeholder(McpBlankValue::New);
                self.mcp_secret_rows.push(Self::make_mcp_secret_row(
                    "",
                    transport,
                    false,
                    placeholder,
                    window,
                    cx,
                ));
            }
        }
        self.mcp_editor_inputs
            .as_ref()
            .expect("MCP editor inputs initialized")
    }

    /// Returns the total number of lazily initialized secondary input entities
    /// currently allocated on this view.
    ///
    /// On a default Chat cold start, this is `0` until the user opens an
    /// overlay, inspector panel, Arena mode, inline sidebar editor, or Settings tab.
    #[must_use]
    pub fn initialized_deferred_input_count(&self) -> usize {
        let mut count = 0usize;
        count += usize::from(self.new_folder_input.is_some());
        count += usize::from(self.tag_input.is_some());
        count += usize::from(self.rename_input.is_some());
        count += usize::from(self.arena_composer_input.is_some());
        count += usize::from(self.quick_ask_input.is_some());
        count += usize::from(self.global_search_input.is_some());
        count += usize::from(self.in_chat_find_input.is_some());
        count += usize::from(self.zed_theme_input.is_some());
        count += usize::from(self.max_tokens_input.is_some());
        count += usize::from(self.inspector_system_prompt_input.is_some());
        count += self.provider_key_inputs.len();
        count += self.provider_url_inputs.len();
        count += self.provider_price_inputs.len() * 2;
        count += usize::from(self.knowledge_folder_input.is_some());
        count += usize::from(self.knowledge_embed_endpoint_input.is_some());
        count += usize::from(self.knowledge_embed_model_input.is_some());
        count += usize::from(self.web_search_url_input.is_some());
        count += usize::from(self.web_search_key_input.is_some());
        count += usize::from(self.import_path_input.is_some());
        count += usize::from(self.sync_folder_input.is_some());
        count += usize::from(self.sync_passphrase_input.is_some());
        count += usize::from(self.external_config_path_input.is_some());
        count += usize::from(self.export_path_input.is_some());
        count += usize::from(self.monthly_budget_input.is_some());
        if self.preset_editor_inputs.is_some() {
            count += 8;
        }
        if self.prompt_editor_inputs.is_some() {
            count += 5;
        }
        if self.mcp_editor_inputs.is_some() {
            count += 4;
        }
        count += self.mcp_secret_rows.len() * 2;
        count
    }
}
