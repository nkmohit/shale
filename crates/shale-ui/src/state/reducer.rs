//! Core event reducer translating [`shale_core::CoreEvent`] into [`ShaleUiState`] updates.

use chrono::Utc;
use shale_core::mcp::parse_scoped_tool_key;
use shale_core::{
    ArenaTarget, AutoTitleMode, CoreEvent, CostPeriod, GlobalHotkeyState, MentionCategory,
    MessageStatus, NotificationLevel, PromptLibrary, ProviderKind, ToolCallRecord,
    UpdateCheckStatus, estimate_message_tokens,
};

use super::sidebar::sort_conversation_summaries;
use super::{
    AppMode, CoreEventEffect, KnowledgeCitation, KnowledgeFolder, ShaleUiState, estimate_tokens,
    format_global_shortcut_display,
};

impl ShaleUiState {
    /// Applies an incoming [`CoreEvent`] from the background engine.
    pub fn apply_core_event(&mut self, event: CoreEvent) -> CoreEventEffect {
        let mut effect = CoreEventEffect::default();
        match event {
            CoreEvent::ConversationsLoaded {
                conversations,
                folders,
            } => {
                if conversations.is_empty() {
                    self.accept_initial_conversation = false;
                }
                self.conversations = conversations;
                self.folders = folders;
                self.bump_sidebar_generation();
            }
            CoreEvent::ConversationLoaded { tree } => {
                let loaded_id = tree.conversation().id;
                let switched_conversation =
                    self.active_tree.as_ref().map(|t| t.conversation().id) != Some(loaded_id);
                if self.multi_window_scoped {
                    let active_matches = self
                        .active_tree
                        .as_ref()
                        .is_some_and(|t| t.conversation().id == loaded_id);
                    let explicitly_requested = self.pending_conversation_id == Some(loaded_id)
                        || self.awaiting_new_conversation
                        || self.pending_send.is_some()
                        || (self.accept_initial_conversation && self.active_tree.is_none());
                    if !active_matches && !explicitly_requested {
                        return effect;
                    }
                }
                if self.pending_conversation_id == Some(loaded_id) {
                    self.pending_conversation_id = None;
                }
                self.accept_initial_conversation = false;
                self.awaiting_new_conversation = false;
                self.active_tree = Some(*tree);
                self.invalidate_message_text_cache();
                self.rebuild_active_path_cache();
                if switched_conversation {
                    self.artifact_pane.reset_for_conversation_change();
                } else {
                    self.reconcile_artifact_pane_for_active_branch();
                }
                let count = self.active_message_count();
                let target_row = self.pending_scroll_message_id.take().and_then(|target_id| {
                    self.active_row_index(target_id).map(|ix| (target_id, ix))
                });
                self.editing_message_id = None;
                if let Some((target_id, row_ix)) = target_row {
                    self.highlighted_message_id = Some(target_id);
                    effect.scroll_to_row = Some(row_ix);
                    effect.scroll_to_end = false;
                } else {
                    self.highlighted_message_id = None;
                    effect.scroll_to_end = true;
                }
                if self.in_chat_find_open {
                    self.recompute_in_chat_find_matches();
                }
                if self.pending_send.is_some() {
                    effect.flush_pending_send = Some(loaded_id);
                }
                self.sync_compaction_in_progress();
                effect.reset_scroller = Some(count);
            }
            CoreEvent::ConversationUpdated { conversation } => {
                let mut leaf_changed = false;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation.id
                {
                    leaf_changed = tree.conversation().active_leaf != conversation.active_leaf;
                    *tree.conversation_mut() = conversation.clone();
                }
                if leaf_changed {
                    self.rebuild_active_path_cache();
                    self.reconcile_artifact_pane_for_active_branch();
                    effect.reset_scroller = Some(self.active_message_count());
                }
                let mut needs_sort = false;
                let mut sidebar_changed = false;
                if let Some(summary) = self
                    .conversations
                    .iter_mut()
                    .find(|c| c.id == conversation.id)
                {
                    needs_sort = summary.pinned != conversation.pinned
                        || summary.updated_at != conversation.updated_at;
                    sidebar_changed = needs_sort
                        || summary.title != conversation.title
                        || summary.folder_id != conversation.folder_id;
                    summary.title = conversation.title;
                    summary.folder_id = conversation.folder_id;
                    summary.pinned = conversation.pinned;
                    summary.preset_id = conversation.preset_id;
                    summary.updated_at = conversation.updated_at;
                }
                if needs_sort {
                    sort_conversation_summaries(&mut self.conversations);
                }
                if sidebar_changed {
                    self.bump_sidebar_generation();
                }
            }
            CoreEvent::ConversationSummaryUpdated { summary } => {
                if let Some(existing) = self.conversations.iter_mut().find(|c| c.id == summary.id) {
                    *existing = summary;
                } else {
                    self.conversations.push(summary);
                }
                sort_conversation_summaries(&mut self.conversations);
                self.bump_sidebar_generation();
            }
            CoreEvent::ConversationDeleted { conversation_id } => {
                self.conversations.retain(|c| c.id != conversation_id);
                self.bump_sidebar_generation();
                if self.compacting_conversation_id == Some(conversation_id) {
                    self.compacting_conversation_id = None;
                }
                if self
                    .active_tree
                    .as_ref()
                    .is_some_and(|t| t.conversation().id == conversation_id)
                {
                    self.active_tree = None;
                    self.invalidate_message_text_cache();
                    self.invalidate_active_path_cache();
                    self.artifact_pane.reset_for_conversation_change();
                    effect.reset_scroller = Some(0);
                }
                self.sync_compaction_in_progress();
            }
            CoreEvent::MessageAdded {
                conversation_id,
                message,
            } => {
                let mut added_to_active = false;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    let _ = tree.insert_message(*message);
                    added_to_active = true;
                }
                if added_to_active {
                    self.rebuild_active_path_cache();
                    effect.reset_scroller = Some(self.active_message_count());
                    effect.scroll_to_end = true;
                }
                if let Some(summary) = self
                    .conversations
                    .iter_mut()
                    .find(|c| c.id == conversation_id)
                {
                    summary.message_count += 1;
                    summary.updated_at = Utc::now();
                    self.bump_sidebar_generation();
                }
            }
            CoreEvent::StreamDelta {
                conversation_id,
                message_id,
                text_delta,
                reasoning_delta,
            } => {
                let delta_tokens = estimate_tokens(&text_delta).max(1) as f32;
                let sample = (delta_tokens * 22.0).clamp(18.0, 140.0);
                self.push_token_rate_sample(sample);

                let mut matched_active = false;
                let mut token_delta: Option<(usize, usize)> = None;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    if let Some(msg) = tree.get_mut(message_id) {
                        let before = estimate_message_tokens(msg);
                        msg.content.push_str(&text_delta);
                        if let Some(r_delta) = reasoning_delta {
                            msg.reasoning
                                .get_or_insert_with(String::new)
                                .push_str(&r_delta);
                        }
                        msg.status = MessageStatus::Streaming;
                        let after = estimate_message_tokens(msg);
                        token_delta = Some((before, after));
                    }
                    matched_active = true;
                }
                if matched_active && let Some(ix) = self.active_row_index(message_id) {
                    if !text_delta.is_empty() {
                        self.mark_message_text_dirty(message_id);
                    }
                    if let Some((before, after)) = token_delta {
                        let cache = self.active_path_cache.get_mut();
                        cache.history_tokens = cache
                            .history_tokens
                            .saturating_sub(before)
                            .saturating_add(after);
                    }
                    effect.remeasure_row = Some(ix);
                }
            }
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                usage,
                latency,
                status,
            } => {
                if let Some(lat) = latency
                    && lat.tokens_per_sec.is_finite()
                    && lat.tokens_per_sec >= 0.5
                {
                    self.push_token_rate_sample(lat.tokens_per_sec as f32);
                }
                let mut matched_active = false;
                let mut token_delta: Option<(usize, usize)> = None;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    if let Some(msg) = tree.get_mut(message_id) {
                        let before = estimate_message_tokens(msg);
                        msg.usage = usage;
                        msg.latency = latency;
                        msg.status = status;
                        let after = estimate_message_tokens(msg);
                        token_delta = Some((before, after));
                    }
                    matched_active = true;
                }
                if matched_active {
                    if let Some(tree) = self.active_tree.as_ref() {
                        let (active_usage, active_cost_usd) = tree.active_path_usage_and_cost();
                        let cache = self.active_path_cache.get_mut();
                        cache.active_usage = active_usage;
                        cache.active_cost_usd = active_cost_usd;
                    }
                    self.invalidate_branch_map_cache();
                    if let Some(ix) = self.active_row_index(message_id) {
                        if let Some((before, after)) = token_delta {
                            let cache = self.active_path_cache.get_mut();
                            cache.history_tokens = cache
                                .history_tokens
                                .saturating_sub(before)
                                .saturating_add(after);
                        }
                        effect.remeasure_row = Some(ix);
                    }
                }
            }
            CoreEvent::StreamError {
                conversation_id,
                message_id,
                error,
            } => {
                let mut matched_active = false;
                let mut token_delta: Option<(usize, usize)> = None;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    if let Some(msg) = tree.get_mut(message_id) {
                        let before = estimate_message_tokens(msg);
                        msg.status = MessageStatus::Error(error.clone());
                        let after = estimate_message_tokens(msg);
                        token_delta = Some((before, after));
                    }
                    matched_active = true;
                }
                if matched_active {
                    self.invalidate_branch_map_cache();
                    if let Some(ix) = self.active_row_index(message_id) {
                        if let Some((before, after)) = token_delta {
                            let cache = self.active_path_cache.get_mut();
                            cache.history_tokens = cache
                                .history_tokens
                                .saturating_sub(before)
                                .saturating_add(after);
                        }
                        effect.remeasure_row = Some(ix);
                    }
                }
                self.push_notification(NotificationLevel::Error, "Stream error", error);
            }
            CoreEvent::ArenaStarted { session } => {
                if self.arena_slots.len() != session.columns.len()
                    || self
                        .arena_slots
                        .iter()
                        .zip(session.columns.iter())
                        .any(|(s, c)| {
                            s.provider_kind != c.provider_kind || s.model_id != c.model_id
                        })
                {
                    self.arena_slots = session
                        .columns
                        .iter()
                        .map(|col| ArenaTarget {
                            provider_id: self
                                .providers
                                .iter()
                                .find(|c| c.kind == col.provider_kind)
                                .map(|c| c.id),
                            provider_kind: col.provider_kind,
                            model_id: col.model_id.clone(),
                            params: col.params.clone(),
                        })
                        .collect();
                }
                self.arena_session = Some(*session);
                self.invalidate_arena_text_cache();
                self.mode = AppMode::Arena;
            }
            CoreEvent::ArenaDelta {
                session_id,
                column_index,
                text_delta,
                reasoning_delta,
            } => {
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                {
                    let text_changed = !text_delta.is_empty();
                    let _ =
                        session.append_delta(column_index, &text_delta, reasoning_delta.as_deref());
                    if text_changed {
                        self.mark_arena_column_content_dirty(column_index);
                    }
                }
            }
            CoreEvent::ArenaColumnFinished {
                session_id,
                column_index,
                usage,
                latency,
                cost_usd,
                status,
            } => {
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                    && let Some(col) = session.columns.get_mut(column_index)
                {
                    let is_error = matches!(status, MessageStatus::Error(_));
                    col.usage = usage;
                    col.latency = latency;
                    col.cost_usd = cost_usd;
                    col.status = status;
                    if is_error && session.winner == Some(column_index) {
                        session.winner = None;
                    }
                }
            }
            CoreEvent::ArenaWinnerPicked {
                session_id,
                column_index,
            } => {
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                {
                    let _ = session.pick_winner(column_index);
                }
            }
            CoreEvent::QuickAskDelta {
                request_id,
                text_delta,
                reasoning_delta: _,
            } => {
                if self.quick_ask.active_request_id == Some(request_id) {
                    self.quick_ask.response.push_str(&text_delta);
                    self.quick_ask.is_streaming = true;
                    self.quick_ask.error = None;
                }
            }
            CoreEvent::QuickAskCompleted {
                request_id,
                usage,
                latency,
                status,
            } => {
                if self.quick_ask.active_request_id == Some(request_id) {
                    self.quick_ask.is_streaming = false;
                    self.quick_ask.active_request_id = None;
                    self.quick_ask.response_status = Some(status.clone());
                    if usage.is_some() {
                        self.quick_ask.usage = usage;
                    }
                    if latency.is_some() {
                        self.quick_ask.latency = latency;
                    }
                    if let MessageStatus::Error(err) = status {
                        self.quick_ask.error = Some(err);
                    }
                }
            }
            CoreEvent::QuickAskError { request_id, error } => {
                if self.quick_ask.active_request_id == Some(request_id) {
                    self.quick_ask.is_streaming = false;
                    self.quick_ask.active_request_id = None;
                    self.quick_ask.response_status = Some(MessageStatus::Error(error.clone()));
                    self.quick_ask.error = Some(error);
                }
            }
            CoreEvent::QuickAskTriggered => {
                effect.open_quick_ask = true;
            }
            CoreEvent::ToolApprovalRequested {
                conversation_id,
                message_id,
                mut tool_call,
            } => {
                let auto_allow = self
                    .always_allow_tools
                    .contains(&tool_call.scoped_tool_key());
                if auto_allow {
                    tool_call.approval = shale_core::ToolApprovalState::Approved;
                    effect.auto_approve_tool_call =
                        Some((conversation_id, message_id, tool_call.id));
                }
                let mut matched_active = false;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    if let Some(msg) = tree.get_mut(message_id) {
                        upsert_tool_call(&mut msg.tool_calls, tool_call);
                    }
                    matched_active = true;
                }
                if matched_active {
                    self.invalidate_active_path_cache();
                    if let Some(ix) = self.active_row_index(message_id) {
                        effect.remeasure_row = Some(ix);
                    }
                }
            }
            CoreEvent::ToolCallUpdated {
                conversation_id,
                message_id,
                tool_call,
            } => {
                let mut matched_active = false;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    if let Some(msg) = tree.get_mut(message_id) {
                        upsert_tool_call(&mut msg.tool_calls, tool_call);
                    }
                    matched_active = true;
                }
                if matched_active {
                    self.invalidate_active_path_cache();
                    if let Some(ix) = self.active_row_index(message_id) {
                        effect.remeasure_row = Some(ix);
                    }
                }
            }
            CoreEvent::McpServersUpdated { servers, tools } => {
                self.mcp_servers = servers;
                self.mcp_tools = tools;
            }
            CoreEvent::SearchResults {
                query,
                hits,
                elapsed_ms,
            } => {
                self.search_query = query;
                self.search_hits = hits;
                self.search_elapsed_ms = elapsed_ms;
            }
            CoreEvent::ModelsUpdated {
                provider_id,
                provider,
                models,
            } => {
                let model_count = models.len();
                if let Some(pid) = provider_id {
                    self.models_by_provider_id.insert(pid, models.clone());
                }
                if provider_id.is_some() && provider == ProviderKind::OpenAiCompatible {
                    for model in models {
                        if let Some(existing) = self
                            .models
                            .iter_mut()
                            .find(|m| m.provider_kind == provider && m.id == model.id)
                        {
                            *existing = model;
                        } else {
                            self.models.push(model);
                        }
                    }
                } else {
                    self.models.retain(|m| m.provider_kind != provider);
                    self.models.extend(models);
                }
                self.sync_quick_ask_model();
                self.resolve_refresh_models_toast_on_update(provider_id, provider, model_count);
                self.sync_default_arena_slots();
            }
            CoreEvent::ProvidersUpdated {
                providers,
                configured_keys,
                configured_provider_ids,
            } => {
                self.providers = providers;
                self.configured_keys = configured_keys;
                self.configured_provider_ids = configured_provider_ids;
                self.sync_quick_ask_model();
                self.sync_default_arena_slots();
                effect.sync_provider_urls = true;
            }
            CoreEvent::PresetsUpdated {
                presets,
                active_preset_id,
            } => {
                self.presets = presets;
                self.active_preset_id = active_preset_id;
                effect.sync_model_params = true;
            }
            CoreEvent::PromptTemplatesUpdated { templates } => {
                self.prompt_library = PromptLibrary::from_templates(templates);
            }
            CoreEvent::PreferencesLoaded { mut preferences } => {
                preferences.sanitize();
                self.send_mode = preferences.send_mode;
                self.active_theme_name = preferences.active_theme_name.clone();
                self.is_dark = preferences.is_dark;
                self.ui_font_scale = preferences.ui_font_scale;
                self.prose_size_px = preferences.prose_size_px;
                self.code_size_px = preferences.code_size_px;
                self.line_height = preferences.line_height;
                self.compact_density = preferences.compact_density;
                self.show_perf_chip = preferences.show_perf_chip;
                if !self.multi_window_scoped || !self.preferences_hydrated {
                    self.sidebar_collapsed = preferences.sidebar_collapsed;
                    self.inspector_collapsed = preferences.inspector_collapsed;
                }
                self.preferences_hydrated = true;
                self.reduced_motion = preferences.reduced_motion;
                self.always_visible_focus_rings = preferences.always_visible_focus_rings;
                self.monthly_budget_usd = preferences.monthly_budget_usd;
                self.budget_warning_pct = preferences.budget_warning_pct;
                self.confirm_over_budget_send = preferences.confirm_over_budget_send;
                self.auto_title_mode = preferences.auto_title_mode;
                self.auto_title_conversations = preferences.auto_title_mode != AutoTitleMode::Off;
                self.knowledge_rag_enabled = preferences.knowledge_rag_enabled;
                self.global_quick_ask_shortcut = preferences.global_quick_ask_shortcut.clone();
                self.keep_in_tray = preferences.keep_in_tray;
                self.global_hotkey_status.shortcut =
                    format_global_shortcut_display(&self.global_quick_ask_shortcut);
                self.knowledge_embeddings = preferences.knowledge_embeddings;
                self.always_allow_tools = preferences
                    .always_allow_tools
                    .into_iter()
                    .filter(|k| parse_scoped_tool_key(k).is_some())
                    .collect();
                self.active_provider_id = preferences.active_provider_id;
                self.active_provider = preferences.active_provider;
                self.active_model_id = preferences.active_model_id;
                self.model_params = preferences.model_params;
                self.sync_quick_ask_model();
                self.sync_default_arena_slots();
                effect.apply_preferences_theme = Some((
                    self.active_theme_name.clone(),
                    self.is_dark,
                    self.ui_font_scale,
                ));
                effect.sync_send_mode = Some(self.send_mode);
                effect.sync_monthly_budget = Some(self.monthly_budget_usd);
                effect.sync_knowledge_embeddings = true;
                effect.sync_model_params = true;
            }
            CoreEvent::KnowledgeFoldersUpdated { folders } => {
                self.knowledge_folders = folders
                    .into_iter()
                    .map(|f| KnowledgeFolder {
                        id: f.id,
                        name: f.name,
                        path: f.root_path,
                        indexed_files: usize::try_from(f.doc_count).unwrap_or(usize::MAX),
                        chunk_count: usize::try_from(f.chunk_count).unwrap_or(usize::MAX),
                        enabled: f.enabled,
                    })
                    .collect();
            }
            CoreEvent::KnowledgeFolderIndexed {
                folder_id,
                files_indexed,
                chunks_indexed,
                elapsed_ms,
            } => {
                if let Some(folder) = self
                    .knowledge_folders
                    .iter_mut()
                    .find(|f| f.id == folder_id)
                {
                    folder.indexed_files = files_indexed;
                    folder.chunk_count = chunks_indexed;
                }
                self.push_notification(
                    NotificationLevel::Success,
                    "Knowledge folder indexed",
                    format!("{files_indexed} files · {chunks_indexed} chunks in {elapsed_ms}ms"),
                );
            }
            CoreEvent::KnowledgeCitationsLoaded {
                conversation_id,
                message_id,
                citations,
            } => {
                let mapped: Vec<KnowledgeCitation> = citations
                    .into_iter()
                    .map(|c| KnowledgeCitation {
                        index: c.citation_index,
                        path: c.relative_path,
                        line: c.start_line,
                        excerpt: c.excerpt,
                    })
                    .collect();
                self.message_citations.insert(message_id, mapped);
                if self
                    .active_tree
                    .as_ref()
                    .is_some_and(|tree| tree.conversation().id == conversation_id)
                    && let Some(ix) = self.active_row_index(message_id)
                {
                    effect.remeasure_row = Some(ix);
                }
            }
            CoreEvent::KnowledgePreviewResults { query, hits } => {
                let matches_active = self.mention_trigger.as_ref().is_some_and(|t| {
                    t.category == Some(MentionCategory::Knowledge)
                        && t.filter.trim().eq_ignore_ascii_case(query.trim())
                });
                if matches_active {
                    self.knowledge_preview_hits = hits;
                    let len = self.mention_entries().len();
                    if self.mention_selected >= len {
                        self.mention_selected = 0;
                    }
                }
            }
            CoreEvent::IndexedFilesLoaded { files } => {
                self.indexed_files = files;
            }
            CoreEvent::ContextAttachmentReady {
                attachment,
                source_url,
            } => {
                if let Some(url) = source_url {
                    self.pending_url_fetches.retain(|u| u != &url);
                }
                self.composer_attachments.push(attachment);
            }
            CoreEvent::ContextAttachmentFailed { source_url, .. } => {
                if let Some(url) = source_url {
                    self.pending_url_fetches.retain(|u| u != &url);
                }
            }
            CoreEvent::UpdateCheckCompleted { status } => {
                self.update_check_result = Some(status.clone());
                self.update_check_status = Some(match status {
                    UpdateCheckStatus::UpToDate { current_version } => format!(
                        "You are up to date (Shale v{current_version} · SHA-256 verified release channel)."
                    ),
                    UpdateCheckStatus::UpdateAvailable {
                        latest_version,
                        tag,
                        ..
                    } => format!("Update available: Shale v{latest_version} ({tag})."),
                    UpdateCheckStatus::Error { message } => {
                        format!("Update check failed: {message}")
                    }
                });
            }
            CoreEvent::GlobalHotkeyStatusUpdated { status } => {
                if status.state == GlobalHotkeyState::Error {
                    self.global_shortcut_conflict = status.diagnostic.clone();
                } else {
                    self.global_shortcut_conflict = None;
                }
                self.global_hotkey_status = status;
            }
            CoreEvent::LocalRuntimesDiscovered { runtimes } => {
                self.local_discovery_in_progress = false;
                self.local_ollama_detected = runtimes
                    .iter()
                    .any(|r| r.online && r.kind == ProviderKind::Ollama);
                self.discovered_runtimes = runtimes;
                self.sync_quick_ask_model();
                self.sync_default_arena_slots();
            }
            CoreEvent::ExternalConfigImported {
                source_app,
                mcp_servers_imported,
                providers_imported,
            } => {
                self.last_external_config_import =
                    Some((source_app, mcp_servers_imported, providers_imported));
            }
            CoreEvent::ImportCompleted { summary } => {
                self.last_import_summary = Some(summary);
            }
            CoreEvent::CostSummaryUpdated {
                period,
                summary,
                monthly_summary,
            } => {
                if let Some(monthly) = monthly_summary {
                    self.monthly_cost_summary = monthly.clone();
                    self.cost_summaries.insert(CostPeriod::Last30Days, monthly);
                } else if period == CostPeriod::Last30Days {
                    self.monthly_cost_summary = summary.clone();
                }
                self.cost_summaries.insert(period, summary.clone());
                if period == self.cost_period {
                    self.cost_summary = summary;
                }
            }
            CoreEvent::ThemesImported { themes } => {
                for theme in themes {
                    if let Some(slot) = self.custom_themes.iter_mut().find(|t| t.name == theme.name)
                    {
                        *slot = theme;
                    } else {
                        self.custom_themes.push(theme);
                    }
                }
            }
            CoreEvent::SecretStoreStatusChanged { volatile, .. } => {
                self.secret_store_volatile = volatile;
            }
            CoreEvent::BudgetThresholdCrossed {
                scope: _,
                threshold_pct: _,
                current_spend_usd: _,
                budget_usd: _,
            } => {
                // Engine already emits a corresponding Notification toast; UI
                // spend meter derives live status directly from monthly_cost_summary.
            }
            CoreEvent::BranchCompacted {
                conversation_id, ..
            } => {
                if self.compacting_conversation_id.is_none()
                    || self.compacting_conversation_id == Some(conversation_id)
                {
                    self.compacting_conversation_id = None;
                }
                self.sync_compaction_in_progress();
                if self
                    .active_tree
                    .as_ref()
                    .is_some_and(|t| t.conversation().id == conversation_id)
                {
                    self.context_budget_popover_open = false;
                }
            }
            CoreEvent::BranchCompactionFailed {
                conversation_id, ..
            } => {
                if self.compacting_conversation_id.is_none()
                    || self.compacting_conversation_id == Some(conversation_id)
                {
                    self.compacting_conversation_id = None;
                }
                self.sync_compaction_in_progress();
            }
            CoreEvent::Notification {
                level,
                title,
                message,
            } => {
                let refresh_error_provider = title
                    .strip_suffix(" Model Refresh Failed")
                    .or_else(|| title.strip_suffix(" Configuration Error"));
                if let Some(provider_name) = refresh_error_provider
                    && let Some(key) = self.find_refresh_models_toast_key_by_name(provider_name)
                {
                    self.resolve_keyed_notification(&key, level, title, message);
                } else {
                    self.push_notification(level, title, message);
                }
            }
        }
        effect
    }
}

fn upsert_tool_call(list: &mut Vec<ToolCallRecord>, updated: ToolCallRecord) {
    if let Some(existing) = list.iter_mut().find(|tc| tc.id == updated.id) {
        *existing = updated;
    } else {
        list.push(updated);
    }
}
