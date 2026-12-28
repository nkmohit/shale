//! Applies every `CoreEvent` of the engine to the state of a window.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::activity::{ActivityEvent, ActivitySource};
use crate::fallback::StandIn;
use crate::status::AnnouncedAction;
use crate::theme::count_label;
use chrono::Utc;
use shale_core::mcp::parse_scoped_tool_key;
use shale_core::{
    AppCommand, ArenaRequest, ArenaSessionSummary, ArenaTarget, AutoTitleMode, ConversationId,
    ConversationTree, CoreEvent, CostPeriod, FolderId, GlobalHotkeyState, MentionCategory,
    MessageId, MessageStatus, NoticeScope, NotificationLevel, PromptLibrary, ProviderId,
    ProviderKind, RatedReply, Role, SearchIndexStatus, ToolApprovalState, ToolCallRecord,
    UpdateCheckStatus, estimate_message_tokens, estimate_tokens, fold_for_match,
    is_builtin_theme_name, move_text_to_reasoning,
};

use super::ShaleUiState;
use super::arena::PendingArenaLeave;
use super::chat::append_delta_text;
use super::composer_menus::IndexedFileMatchKeys;
use super::knowledge::{KnowledgeCitation, KnowledgeFolder, KnowledgeIndexProgress};
use super::notifications::{
    IMPORT_PROGRESS_TOAST_KEY, KNOWLEDGE_DISCLOSURE_TOAST_KEY, SCHEMA_UPDATED_TOAST_KEY,
    is_import_progress_title, is_import_result_title,
};
use super::presets::ChatSettings;
use super::ratings::RatingNoteEditor;
use super::settings::format_global_shortcut_display;
use super::sidebar::sort_conversation_summaries;
use super::types::{
    AppMode, CoreEventEffect, DeleteTarget, InspectedRequestState, InspectorTab, PendingDelete,
    PreferenceSaveProgress,
};

impl ShaleUiState {
    fn count_added_message(&mut self, conversation_id: ConversationId) {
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

    /// Shows `tree`. `created_here` is for a new chat, see [`Self::adopt_selection_of_new_chat`].
    fn apply_loaded_conversation_tree(
        &mut self,
        tree: ConversationTree,
        created_here: bool,
        effect: &mut CoreEventEffect,
    ) {
        let loaded_id = tree.conversation().id;
        let switched_conversation =
            self.active_tree.as_ref().map(|t| t.conversation().id) != Some(loaded_id);
        if self.pending_conversation_id == Some(loaded_id) {
            self.pending_conversation_id = None;
            // The user opened this chat after any create still in flight, so that create must not
            // pull the window away when it finishes.
            self.pending_create_request_id = None;
        }
        self.unrefreshed_conversation_id = None;
        self.accept_initial_conversation = false;
        self.draft_knowledge_overrides.clear();
        let prev_effective = self.effective_inspected_message_id();
        self.active_tree = Some(tree);
        self.invalidate_message_text_cache();
        self.rebuild_active_path_cache();
        self.pending_delete_message_id = None;
        let scroll_target = self.pending_scroll_message_id.take();
        if let Some(target_id) = scroll_target
            && self.pending_scroll_may_switch_branch
            && self.active_row_index(target_id).is_none()
        {
            // Search covers every branch, so the target can be on an inactive one. Show
            // that branch right away and have the engine activate it too. The target
            // stays pending because the engine answers with another load.
            let switched = self
                .active_tree
                .as_mut()
                .is_some_and(|tree| tree.switch_to_branch(target_id).is_ok());
            if switched {
                self.rebuild_active_path_cache();
                self.pending_scroll_message_id = Some(target_id);
                effect.reveal_message = Some((loaded_id, target_id));
            }
        }
        self.touch_active_conversation_citations();
        if switched_conversation {
            self.restore_conversation_selection();
            self.adopt_selection_of_new_chat(created_here);
            self.sync_active_model();
            effect.sync_model_params = true;
            let _ = self.enforce_message_citations_cap();
            self.artifact_pane.reset_for_conversation_change();
            self.clear_per_conversation_ephemeral_state();
            effect.conversation_changed = true;
        } else {
            let previous_params = self.model_params.clone();
            self.refresh_conversation_selection();
            effect.sync_model_params = self.model_params != previous_params;
            self.reconcile_artifact_pane_for_active_branch();
            let next_effective = self.effective_inspected_message_id();
            if next_effective != prev_effective {
                if self.inspected_request_state.message_id() != next_effective {
                    self.inspected_request_state = InspectedRequestState::Idle;
                    self.inspected_request_seq = self.inspected_request_seq.wrapping_add(1);
                    self.inspected_request_round = 0;
                }
                effect.refresh_inspected_request = true;
            } else if self.inspector_tab == InspectorTab::Request
                && next_effective.is_some_and(|id| {
                    self.inspected_request_state.loaded_for(id).is_none()
                        && !self.inspected_request_state.is_loading(id)
                })
            {
                effect.refresh_inspected_request = true;
            }
        }
        let count = self.active_message_count();
        let target_row = scroll_target.and_then(|target_id| self.active_row_index(target_id));
        // Reloads of the same conversation (branch switch, finished turn) keep the edit
        // alive. Otherwise the edit text must leave the composer together with edit
        // mode, or the next send would post it as a new turn in the loaded chat.
        let edit_target_exists = self.editing_message_id.is_some_and(|id| {
            self.active_tree
                .as_ref()
                .is_some_and(|tree| tree.get(id).is_some())
        });
        if switched_conversation || !edit_target_exists {
            effect.restore_composer_text = self.end_message_edit();
        }
        if let Some(row_ix) = target_row {
            effect.scroll_to_row = Some(row_ix);
            effect.scroll_to_end = false;
        } else {
            effect.scroll_to_end = true;
        }
        self.highlighted_message_id = None;
        self.refresh_in_chat_find_matches();
        // Set last: an open find bar would otherwise move the highlight to its own match.
        if target_row.is_some() {
            self.highlighted_message_id = scroll_target;
        }
        self.sync_compaction_in_progress();
        effect.reset_scroller = Some(count);
    }

    /// Applies an incoming [`CoreEvent`] from the background engine.
    pub fn apply_core_event(&mut self, event: CoreEvent) -> CoreEventEffect {
        let mut effect = CoreEventEffect::default();
        // `Notification` is nothing but a toast and has its own arm below.
        let notice = match &event {
            // `push_reply_error` shows this one, with a link to the conversation.
            CoreEvent::Notification { .. } | CoreEvent::StreamError { .. } => None,
            _ if self.notices_shown_by_app => None,
            other => other.notice(),
        };
        if let Some(notice) = notice
            && match notice.scope {
                NoticeScope::App => true,
                NoticeScope::Window(id) => id == self.window_id,
                NoticeScope::Conversation(id) => self.active_conversation_id() == Some(id),
            }
        {
            self.push_notification(notice.level, notice.title, notice.message);
        }
        match event {
            CoreEvent::ConversationsLoaded {
                conversations,
                folders,
            } => {
                let query_active = !self.search_query.trim().is_empty();
                let conv_meta_changed = if self.conversations_loaded && query_active {
                    let prev_meta: HashMap<ConversationId, (bool, Option<FolderId>, &[String])> =
                        self.conversations
                            .iter()
                            .map(|c| (c.id, (c.archived, c.folder_id, c.tags.as_slice())))
                            .collect();
                    conversations.iter().any(|c| {
                        prev_meta.get(&c.id).is_some_and(|&(arch, fid, tags)| {
                            arch != c.archived || fid != c.folder_id || tags != c.tags.as_slice()
                        })
                    })
                } else {
                    false
                };
                let folder_tree_changed = if self.conversations_loaded
                    && self.global_search_folder_filter.is_some()
                    && query_active
                {
                    let prev_parents: HashMap<FolderId, Option<FolderId>> =
                        self.folders.iter().map(|f| (f.id, f.parent_id)).collect();
                    let next_parents: HashMap<FolderId, Option<FolderId>> =
                        folders.iter().map(|f| (f.id, f.parent_id)).collect();
                    prev_parents != next_parents
                } else {
                    false
                };
                if conversations.is_empty() {
                    self.accept_initial_conversation = false;
                }
                self.conversations = conversations;
                self.conversations_loaded = true;
                self.folders = folders;
                let live_ids: HashSet<ConversationId> =
                    self.conversations.iter().map(|c| c.id).collect();
                self.selected_conversation_ids
                    .retain(|id| live_ids.contains(id));
                if self
                    .last_selected_conversation_id
                    .is_some_and(|id| !live_ids.contains(&id))
                {
                    self.last_selected_conversation_id = None;
                }
                if self.selected_conversation_ids.is_empty() {
                    self.bulk_move_picker_open = false;
                }
                let folder_filter_pruned = self
                    .global_search_folder_filter
                    .is_some_and(|fid| !self.folders.iter().any(|f| f.id == fid));
                if folder_filter_pruned {
                    self.global_search_folder_filter = None;
                }
                let hits_meta_changed = self.sync_search_hits_from_conversations();
                if (folder_filter_pruned
                    || conv_meta_changed
                    || hits_meta_changed
                    || folder_tree_changed)
                    && query_active
                {
                    effect.repeat_global_search = true;
                }
                self.bump_sidebar_generation();
            }
            CoreEvent::ConversationLoaded { mut tree } => {
                self.keep_unconfirmed_selection(tree.conversation_mut());
                let loaded_id = tree.conversation().id;
                self.track_loaded_tree(&tree);
                if self.multi_window_scoped {
                    let active_matches = self
                        .active_tree
                        .as_ref()
                        .is_some_and(|t| t.conversation().id == loaded_id);
                    let explicitly_requested = self.pending_conversation_id == Some(loaded_id)
                        || (self.accept_initial_conversation
                            && self.active_tree.is_none()
                            && self.pending_create_request_id.is_none()
                            && self.pending_sends.is_empty());
                    if !active_matches && !explicitly_requested {
                        return effect;
                    }
                }
                // Keep `pending_sends` on a generic `ConversationLoaded`. Only the matching
                // `ConversationCreated` or `ConversationCreateFailed` answers one.
                self.apply_loaded_conversation_tree(*tree, false, &mut effect);
            }
            CoreEvent::ConversationCreated { request_id, tree } => {
                let accepts_uncorrelated = self.accepts_uncorrelated_create(request_id);
                let is_current_create =
                    request_id.is_some() && self.pending_create_request_id == request_id;
                let loaded_id = tree.conversation().id;
                let pending = self.take_pending_send(request_id);
                // Folder choices made in a blank chat belong to the conversation created for
                // it. If the user has opened another chat since, they come with the message.
                let choices =
                    if (is_current_create || accepts_uncorrelated) && self.active_tree.is_none() {
                        std::mem::take(&mut self.draft_knowledge_overrides)
                    } else {
                        pending
                            .as_ref()
                            .map(|p| p.knowledge_overrides.clone())
                            .unwrap_or_default()
                    };
                if !choices.is_empty() {
                    self.conversation_knowledge_overrides
                        .insert(loaded_id, choices.clone());
                    effect.persist_knowledge_overrides = Some((loaded_id, choices));
                }
                if is_current_create {
                    self.pending_create_request_id = None;
                }
                // A superseded create still delivers its message, but leaves the window on
                // whatever the user opened since.
                if is_current_create || accepts_uncorrelated {
                    self.apply_loaded_conversation_tree(*tree, is_current_create, &mut effect);
                }
            }
            CoreEvent::ConversationCreateFailed { request_id, error } => {
                let accepts_uncorrelated = self.accepts_uncorrelated_create(request_id);
                let is_current_create =
                    request_id.is_some() && self.pending_create_request_id == request_id;
                let failed_send = self.take_pending_send(request_id);
                if failed_send.is_none() && !is_current_create && !accepts_uncorrelated {
                    return effect;
                }
                if is_current_create {
                    self.pending_create_request_id = None;
                }
                if let Some(failed) = failed_send {
                    // Only offer the draft to the composer while the window is still on the blank
                    // chat it was sent from. Anywhere else it could be sent to the wrong chat.
                    if is_current_create
                        && self.active_tree.is_none()
                        && self.pending_conversation_id.is_none()
                        && self.composer_attachments.is_empty()
                    {
                        effect.restore_failed_send = Some(failed.request_id);
                    }
                    self.failed_sends.push(failed);
                }
                self.push_notification(NotificationLevel::Error, "Create Failed", error);
            }
            CoreEvent::ConversationLoadFailed {
                conversation_id, ..
            } => {
                // Stop waiting, so a later lag resync refreshes the chat on screen again.
                if self.pending_conversation_id == Some(conversation_id) {
                    self.pending_conversation_id = None;
                }
            }
            // The root view owns the composer and handles these.
            CoreEvent::ComposerDraftLoaded { .. }
            | CoreEvent::SendRejected { .. }
            | CoreEvent::EditRejected { .. }
            | CoreEvent::QuickAskPromotionFailed { .. } => {}
            CoreEvent::ConversationUpdated { mut conversation } => {
                self.keep_unconfirmed_selection(&mut conversation);
                let mut leaf_changed = false;
                let mut search_meta_changed = false;
                let is_active = self.active_conversation_id() == Some(conversation.id);
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation.id
                {
                    leaf_changed = tree.conversation().active_leaf != conversation.active_leaf;
                    search_meta_changed = tree.conversation().folder_id != conversation.folder_id
                        || tree.conversation().archived != conversation.archived
                        || tree.conversation().tags != conversation.tags;
                    // The chat was moved, or a preset was picked for it in another window.
                    if tree.conversation().preset_over_workspace()
                        != conversation.preset_over_workspace()
                    {
                        self.selection_follows_conversation = true;
                    }
                    tree.set_conversation(conversation.clone());
                }
                if leaf_changed {
                    self.rebuild_active_path_cache();
                    self.refresh_in_chat_find_matches();
                    self.reconcile_artifact_pane_for_active_branch();
                    effect.reset_scroller = Some(self.active_message_count());
                }
                let hits_meta_changed = self.sync_search_hit_metadata(
                    conversation.id,
                    &conversation.title,
                    conversation.archived,
                    conversation.folder_id,
                    &conversation.tags,
                );
                let mut needs_sort = false;
                let mut sidebar_changed = false;
                if let Some(summary) = self
                    .conversations
                    .iter_mut()
                    .find(|c| c.id == conversation.id)
                {
                    needs_sort = summary.pinned != conversation.pinned
                        || summary.updated_at != conversation.updated_at;
                    let summary_meta_changed = summary.folder_id != conversation.folder_id
                        || summary.archived != conversation.archived
                        || summary.tags != conversation.tags;
                    search_meta_changed |= summary_meta_changed;
                    sidebar_changed =
                        needs_sort || summary_meta_changed || summary.title != conversation.title;
                    summary.title = conversation.title;
                    summary.folder_id = conversation.folder_id;
                    summary.pinned = conversation.pinned;
                    summary.archived = conversation.archived;
                    summary.tags = conversation.tags;
                    summary.preset_id = conversation.preset_id;
                    summary.updated_at = conversation.updated_at;
                }
                if (search_meta_changed || hits_meta_changed)
                    && !self.search_query.trim().is_empty()
                {
                    effect.repeat_global_search = true;
                }
                if needs_sort {
                    sort_conversation_summaries(&mut self.conversations);
                }
                if sidebar_changed {
                    self.bump_sidebar_generation();
                }
                if is_active {
                    // Another window may have changed this chat's selection.
                    let previous_params = self.model_params.clone();
                    self.refresh_conversation_selection();
                    effect.sync_model_params = self.model_params != previous_params;
                }
            }
            CoreEvent::ConversationSelectionNotSaved {
                conversation_id,
                preset_id,
                model,
                params,
            } => {
                self.forget_unsaved_selection(conversation_id, preset_id, &model, &params);
            }
            CoreEvent::ConversationSummaryUpdated { summary } => {
                let hits_meta_changed = self.sync_search_hit_metadata(
                    summary.id,
                    &summary.title,
                    summary.archived,
                    summary.folder_id,
                    &summary.tags,
                );
                let mut search_meta_changed = false;
                if let Some(existing) = self.conversations.iter_mut().find(|c| c.id == summary.id) {
                    search_meta_changed = existing.folder_id != summary.folder_id
                        || existing.archived != summary.archived
                        || existing.tags != summary.tags;
                    *existing = summary;
                } else {
                    self.conversations.push(summary);
                }
                if (search_meta_changed || hits_meta_changed)
                    && !self.search_query.trim().is_empty()
                {
                    effect.repeat_global_search = true;
                }
                sort_conversation_summaries(&mut self.conversations);
                self.bump_sidebar_generation();
            }
            // Handled by the root view, which owns the text of the dialog.
            CoreEvent::FolderSaveFinished { .. } => {}
            CoreEvent::ConversationDeleted { conversation_id } => {
                // The note has nothing left to belong to, so it is not saved.
                if self.rating_note_editor.is_some_and(|editor| {
                    matches!(editor.reply, RatedReply::Message { conversation_id: rated, .. }
                        if rated == conversation_id)
                }) {
                    self.rating_note_editor = None;
                }
                self.prune_conversation_citations(conversation_id);
                // Another window may delete the thread while this one still asks about it.
                if matches!(
                    &self.pending_delete,
                    Some(PendingDelete {
                        target: DeleteTarget::Conversation { conversation_id: id, .. },
                        ..
                    }) if *id == conversation_id
                ) {
                    self.pending_delete = None;
                }
                if let Some(PendingDelete {
                    target:
                        DeleteTarget::Conversations {
                            conversation_ids, ..
                        },
                    ..
                }) = &mut self.pending_delete
                {
                    conversation_ids.retain(|id| *id != conversation_id);
                    if conversation_ids.is_empty() {
                        self.pending_delete = None;
                    }
                }
                self.selected_conversation_ids.remove(&conversation_id);
                if self.last_selected_conversation_id == Some(conversation_id) {
                    self.last_selected_conversation_id = None;
                }
                if self.selected_conversation_ids.is_empty() {
                    self.bulk_move_picker_open = false;
                }
                if self.tagging_conversation_id == Some(conversation_id) {
                    self.tagging_conversation_id = None;
                }
                self.conversation_knowledge_overrides
                    .remove(&conversation_id);
                self.deleting_messages
                    .retain(|(id, _)| *id != conversation_id);
                self.tool_round_progress
                    .retain(|(id, _), _| *id != conversation_id);
                self.context_trimmed_counts
                    .retain(|(id, _), _| *id != conversation_id);
                self.forget_conversation_activity(conversation_id);
                self.conversations.retain(|c| c.id != conversation_id);
                if self
                    .arena_branch_point
                    .as_ref()
                    .is_some_and(|point| point.conversation_id == conversation_id)
                {
                    self.change_arena_branch_point(None);
                }
                if let Some(session) = &mut self.arena_session
                    && session
                        .context
                        .is_some_and(|context| context.conversation_id == conversation_id)
                {
                    // The answers can still be continued, but only as a new conversation.
                    session.context = None;
                }
                effect.repeat_global_search = self.drop_search_hits_of(conversation_id);
                self.bump_sidebar_generation();
                if self.pending_conversation_id == Some(conversation_id) {
                    self.pending_conversation_id = None;
                }
                if self.compacting_conversation_id == Some(conversation_id) {
                    self.compacting_conversation_id = None;
                }
                if self
                    .active_tree
                    .as_ref()
                    .is_some_and(|t| t.conversation().id == conversation_id)
                {
                    self.active_tree = None;
                    effect.restore_composer_text = self.end_message_edit();
                    self.invalidate_message_text_cache();
                    self.rebuild_active_path_cache();
                    self.refresh_in_chat_find_matches();
                    self.artifact_pane.reset_for_conversation_change();
                    self.clear_per_conversation_ephemeral_state();
                    self.in_chat_find_matches.clear();
                    self.in_chat_find_matches.shrink_to_fit();
                    self.in_chat_find_matches_by_message.clear();
                    self.in_chat_find_matches_by_message.shrink_to_fit();
                    self.in_chat_find_matched_rows.clear();
                    self.in_chat_find_matched_rows.shrink_to_fit();
                    self.in_chat_find_current = 0;
                    effect.conversation_changed = true;
                    effect.reset_scroller = Some(0);
                }
                if self.active_tree.is_none() && self.workspace_selection.is_some() {
                    self.restore_workspace_selection();
                    effect.sync_model_params = true;
                }
                self.sync_compaction_in_progress();
            }
            CoreEvent::ConversationBranchesCounted {
                conversation_id,
                branch_count: counted,
            } => {
                if let Some(PendingDelete {
                    target:
                        DeleteTarget::Conversation {
                            conversation_id: id,
                            branch_count,
                            ..
                        },
                    ..
                }) = &mut self.pending_delete
                    && *id == conversation_id
                {
                    *branch_count = Some(counted);
                }
            }
            CoreEvent::MessageDeletePending {
                conversation_id,
                message_id,
            } => {
                self.deleting_messages.insert((conversation_id, message_id));
            }
            CoreEvent::MessageDeleted {
                conversation_id,
                message_id,
                active_leaf,
            } => {
                self.deleting_messages
                    .remove(&(conversation_id, message_id));
                effect.repeat_global_search = self.drop_search_hits_of(conversation_id);
                let prev_effective = self.effective_inspected_message_id();
                let removed = self
                    .active_tree
                    .as_mut()
                    .filter(|tree| tree.conversation().id == conversation_id)
                    .and_then(|tree| {
                        let removed = tree.remove_subtree(message_id).ok()?;
                        // The engine may remember a different branch below the fallback
                        // sibling, and its choice is the one that was persisted.
                        let mut conversation = tree.conversation().clone();
                        conversation.active_leaf = active_leaf;
                        tree.set_conversation(conversation);
                        Some(removed)
                    });
                if let Some(removed) = removed {
                    let removed: HashSet<MessageId> = removed.into_iter().collect();
                    for &id in &removed {
                        self.remove_message_citation(id);
                        self.expanded_reasoning.remove(&id);
                        self.unsaved_reply_ids.remove(&id);
                        self.tool_round_progress.remove(&(conversation_id, id));
                        self.context_trimmed_counts.remove(&(conversation_id, id));
                    }
                    self.message_citation_order
                        .retain(|id| !removed.contains(id));
                    if matches!(
                        self.rating_note_editor,
                        Some(RatingNoteEditor {
                            reply: RatedReply::Message { message_id, .. },
                            ..
                        }) if removed.contains(&message_id)
                    ) {
                        self.rating_note_editor = None;
                    }
                    if self
                        .editing_message_id
                        .is_some_and(|id| removed.contains(&id))
                    {
                        // The draft that the edit replaced comes back into the composer.
                        effect.restore_composer_text = self.end_message_edit();
                    }
                    for slot in [
                        &mut self.copied_message_id,
                        &mut self.copied_plain_message_id,
                        &mut self.highlighted_message_id,
                        &mut self.pending_delete_message_id,
                        &mut self.inspected_message_id,
                        &mut self.inspected_request_copied_id,
                    ] {
                        if slot.is_some_and(|id| removed.contains(&id)) {
                            *slot = None;
                        }
                    }
                    if self
                        .inspected_request_state
                        .message_id()
                        .is_some_and(|id| removed.contains(&id))
                    {
                        self.inspected_request_state = InspectedRequestState::Idle;
                        self.inspected_request_seq = self.inspected_request_seq.wrapping_add(1);
                        self.inspected_request_round = 0;
                    }
                    self.invalidate_message_text_cache();
                    self.rebuild_active_path_cache();
                    self.reconcile_artifact_pane_for_active_branch();
                    if self.effective_inspected_message_id() != prev_effective {
                        effect.refresh_inspected_request = true;
                    }
                    if self.in_chat_find_open {
                        self.recompute_in_chat_find_matches();
                    }
                    effect.reset_scroller = Some(self.active_message_count());
                    effect.scroll_to_end = true;
                }
            }
            CoreEvent::MessageDeleteFailed {
                conversation_id,
                message_id,
            } => {
                self.deleting_messages
                    .remove(&(conversation_id, message_id));
            }
            CoreEvent::MessageAdded {
                conversation_id,
                message,
            } => {
                let mut added_to_active = false;
                let prev_effective = self.effective_inspected_message_id();
                let streaming_reply_id = (message.role == Role::Assistant
                    && message.status.is_in_progress())
                .then_some(message.id);
                if let Some(message_id) = streaming_reply_id {
                    self.activity.reply_running(conversation_id, message_id);
                }
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    let _ = tree.insert_message(*message);
                    added_to_active = true;
                }
                if added_to_active {
                    self.rebuild_active_path_cache();
                    if self.effective_inspected_message_id() != prev_effective {
                        if self.inspected_request_state.message_id()
                            != self.effective_inspected_message_id()
                        {
                            self.inspected_request_round = 0;
                        }
                        effect.refresh_inspected_request = true;
                    }
                    self.refresh_in_chat_find_matches();
                    effect.reset_scroller = Some(self.active_message_count());
                    effect.scroll_to_end = true;
                    if let Some(message_id) = streaming_reply_id {
                        self.announce_reply_started(message_id);
                    }
                }
                self.count_added_message(conversation_id);
            }
            CoreEvent::InactiveMessageAdded {
                conversation_id,
                message,
            } => {
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    let parent_id = message.parent_id;
                    // `insert_message` opens the new message, so the open branch is put back.
                    let open_leaf = tree.conversation().active_leaf;
                    let _ = tree.insert_message(*message);
                    tree.conversation_mut().active_leaf = open_leaf;
                    self.rebuild_active_path_cache();
                    // A visible sibling of the new message may gain its branch switcher.
                    let sibling_row = match parent_id {
                        Some(parent_id) => self.active_row_index(parent_id).map(|row| row + 1),
                        None => Some(0),
                    };
                    if let Some(row) = sibling_row.filter(|row| *row < self.active_message_count())
                    {
                        effect.push_remeasure_row(row);
                    }
                }
                self.count_added_message(conversation_id);
            }
            CoreEvent::StreamDelta {
                conversation_id,
                message_id,
                text_delta,
                reasoning_delta,
            } => {
                self.activity.reply_running(conversation_id, message_id);
                if self.active_conversation_id() == Some(conversation_id) {
                    let delta_tokens = estimate_tokens(&text_delta).max(1) as f32;
                    let sample = (delta_tokens * 22.0).clamp(18.0, 140.0);
                    self.push_token_rate_sample(sample);

                    // Resolve the row first: this refreshes a stale cache from the message
                    // as it was before the delta, so the delta is never counted twice.
                    let row_ix = self.active_row_index(message_id);
                    if let Some(msg) = self
                        .active_tree
                        .as_mut()
                        .and_then(|tree| tree.get_mut(message_id))
                    {
                        if row_ix.is_some() {
                            self.active_path_cache.get_mut().append_stream_delta(
                                msg,
                                &text_delta,
                                reasoning_delta.as_deref(),
                            );
                        } else {
                            append_delta_text(msg, &text_delta, reasoning_delta.as_deref());
                        }
                    }
                    self.announce_reply_started(message_id);
                    // Also for replies on another branch, whose cached text would otherwise be
                    // stale when the user navigates back.
                    if !text_delta.is_empty() {
                        self.mark_message_text_dirty(message_id);
                    }
                    if reasoning_delta.is_some() {
                        self.reasoning_text_cache.get_mut().mark_dirty(message_id);
                    }
                    let cache = self.active_path_cache.get_mut();
                    if cache.generating_message_id != Some(message_id)
                        && let Some(tree) = self.active_tree.as_ref()
                        && tree.get(message_id).is_some()
                    {
                        cache.track_generating_message(tree, message_id);
                    }
                    if let Some(ix) = row_ix {
                        self.extend_in_chat_find_matches(
                            ix,
                            message_id,
                            reasoning_delta.map_or(0, |delta| delta.len()),
                            text_delta.len(),
                        );
                        effect.remeasure_row = Some(ix);
                    }
                }
            }
            CoreEvent::StreamTextWasReasoning {
                conversation_id,
                message_id,
                content_start,
            } => {
                if self.active_conversation_id() == Some(conversation_id) {
                    let row_ix = self.active_row_index(message_id);
                    if let Some(msg) = self
                        .active_tree
                        .as_mut()
                        .and_then(|tree| tree.get_mut(message_id))
                    {
                        let before = estimate_message_tokens(msg);
                        move_text_to_reasoning(&mut msg.content, &mut msg.reasoning, content_start);
                        if row_ix.is_some() {
                            // The next delta notices the new lengths and rescans.
                            self.active_path_cache
                                .get_mut()
                                .replace_history_tokens(before, estimate_message_tokens(msg));
                        }
                    }
                    self.mark_message_text_dirty(message_id);
                    // Matches in the moved text now point to the wrong place.
                    self.refresh_in_chat_find_matches();
                    effect.remeasure_row = row_ix;
                }
            }
            CoreEvent::ToolRoundProgress {
                conversation_id,
                message_id,
                round,
                max_rounds,
            } => {
                self.tool_round_progress
                    .insert((conversation_id, message_id), (round, max_rounds));
                if self.active_conversation_id() == Some(conversation_id)
                    && let Some(ix) = self.active_row_index(message_id)
                {
                    effect.remeasure_row = Some(ix);
                }
                if self.active_conversation_id() == Some(conversation_id)
                    && self.inspector_tab == InspectorTab::Request
                    && self.effective_inspected_message_id() == Some(message_id)
                {
                    self.inspected_request_state = InspectedRequestState::Idle;
                    self.inspected_request_seq = self.inspected_request_seq.wrapping_add(1);
                    effect.refresh_inspected_request = true;
                }
            }
            CoreEvent::StreamContextTrimmed {
                conversation_id,
                message_id,
                dropped_count,
            } => {
                if dropped_count > 0 {
                    self.context_trimmed_counts
                        .insert((conversation_id, message_id), dropped_count);
                } else {
                    self.context_trimmed_counts
                        .remove(&(conversation_id, message_id));
                }
                if self.active_conversation_id() == Some(conversation_id)
                    && let Some(ix) = self.active_row_index(message_id)
                {
                    effect.remeasure_row = Some(ix);
                }
            }
            CoreEvent::StreamFallback {
                conversation_id,
                message_id,
                provider_id,
                model_id,
                fallback_from_model,
                pricing,
            } => {
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                    && let Some(msg) = tree.get_mut(message_id)
                {
                    let before = estimate_message_tokens(msg);
                    msg.provider_id = Some(provider_id);
                    msg.model_id = Some(model_id);
                    msg.fallback_from_model = Some(fallback_from_model);
                    msg.pricing = pricing;
                    let after = estimate_message_tokens(msg);
                    if let Some(ix) = self.active_row_index(message_id) {
                        self.active_path_cache
                            .get_mut()
                            .replace_history_tokens(before, after);
                        effect.remeasure_row = Some(ix);
                    }
                }
            }
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                usage,
                latency,
                pricing,
                status,
            } => {
                self.announced_reply_ids.remove(&message_id);
                self.tool_round_progress
                    .remove(&(conversation_id, message_id));
                effect.activity = self.track_reply_ended(conversation_id, message_id, &status);
                if self.active_conversation_id() == Some(conversation_id)
                    && let Some(lat) = latency
                    && lat.tokens_per_sec.is_finite()
                    && lat.tokens_per_sec >= 0.5
                {
                    self.push_token_rate_sample(lat.tokens_per_sec as f32);
                }
                let mut matched_active = false;
                let mut cleared_pending = false;
                let mut token_delta: Option<(usize, usize)> = None;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    if let Some(msg) = tree.get_mut(message_id) {
                        let before = estimate_message_tokens(msg);
                        msg.usage = usage;
                        msg.latency = latency;
                        msg.pricing = pricing;
                        if !matches!(status, MessageStatus::Error(_)) {
                            msg.error_kind = None;
                        }
                        msg.status = status;
                        if !msg.status.is_in_progress() {
                            for tc in &msg.tool_calls {
                                if tc.approval == ToolApprovalState::Pending {
                                    self.staged_always_allow.remove(&tc.id);
                                    cleared_pending = true;
                                }
                            }
                        }
                        let after = estimate_message_tokens(msg);
                        token_delta = Some((before, after));
                    }
                    matched_active = true;
                }
                if matched_active {
                    self.mark_message_text_dirty(message_id);
                    self.announce_reply_finished(message_id);
                    if let Some(tree) = self.active_tree.as_ref() {
                        let (active_usage, active_cost_usd) = tree.active_path_usage_and_cost();
                        let active_unknown_costs = tree.active_path_unknown_costs();
                        let cache = self.active_path_cache.get_mut();
                        cache.active_usage = active_usage;
                        cache.active_cost_usd = active_cost_usd;
                        cache.active_unknown_costs = active_unknown_costs;
                    }
                    if cleared_pending {
                        self.invalidate_active_path_cache();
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
                    self.follow_joined_artifact();
                    if self.effective_inspected_message_id() == Some(message_id) {
                        self.inspected_request_state = InspectedRequestState::Idle;
                        self.inspected_request_seq = self.inspected_request_seq.wrapping_add(1);
                        effect.refresh_inspected_request = true;
                    }
                }
            }
            CoreEvent::ReplySaveStateChanged {
                conversation_id: _,
                message_id,
                saved,
            } => {
                let changed = if saved {
                    self.unsaved_reply_ids.remove(&message_id)
                } else {
                    self.unsaved_reply_ids.insert(message_id)
                };
                if changed {
                    effect.remeasure_row = self.active_row_index(message_id);
                }
            }
            CoreEvent::StreamError {
                conversation_id,
                message_id,
                error,
                error_kind,
                usage,
            } => {
                self.announced_reply_ids.remove(&message_id);
                self.tool_round_progress
                    .remove(&(conversation_id, message_id));
                effect.activity = self.track_reply_ended(
                    conversation_id,
                    message_id,
                    &MessageStatus::Error(error.clone()),
                );
                let mut matched_active = false;
                let mut cleared_pending = false;
                let mut token_delta: Option<(usize, usize)> = None;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    if let Some(msg) = tree.get_mut(message_id) {
                        let before = estimate_message_tokens(msg);
                        msg.status = MessageStatus::Error(error.clone());
                        msg.error_kind = error_kind;
                        msg.usage = usage;
                        for tc in &msg.tool_calls {
                            if tc.approval == ToolApprovalState::Pending {
                                self.staged_always_allow.remove(&tc.id);
                                cleared_pending = true;
                            }
                        }
                        let after = estimate_message_tokens(msg);
                        token_delta = Some((before, after));
                    }
                    matched_active = true;
                }
                if matched_active {
                    self.mark_message_text_dirty(message_id);
                    if let Some(tree) = self.active_tree.as_ref() {
                        let (active_usage, active_cost_usd) = tree.active_path_usage_and_cost();
                        let active_unknown_costs = tree.active_path_unknown_costs();
                        let cache = self.active_path_cache.get_mut();
                        cache.active_usage = active_usage;
                        cache.active_cost_usd = active_cost_usd;
                        cache.active_unknown_costs = active_unknown_costs;
                    }
                    if cleared_pending {
                        self.invalidate_active_path_cache();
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
                    self.follow_joined_artifact();
                    if self.effective_inspected_message_id() == Some(message_id) {
                        self.inspected_request_state = InspectedRequestState::Idle;
                        self.inspected_request_seq = self.inspected_request_seq.wrapping_add(1);
                        effect.refresh_inspected_request = true;
                    }
                }
                if !self.notices_shown_by_app {
                    self.push_reply_error(conversation_id, error);
                }
            }
            CoreEvent::ArenaPromptReturned { window_id, prompt } => {
                if window_id == self.window_id {
                    effect.returned_arena_prompt = Some(prompt);
                }
            }
            CoreEvent::MessageAttachmentAdded {
                conversation_id,
                message_id,
                attachment,
            } => {
                // Generated pictures are not sent again, so the estimates stay as they are.
                let mut is_new = false;
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                    && let Some(msg) = tree.get_mut(message_id)
                    && !msg.attachments.iter().any(|att| att.id == attachment.id)
                {
                    msg.attachments.push(*attachment);
                    is_new = true;
                }
                if is_new && let Some(ix) = self.active_row_index(message_id) {
                    effect.remeasure_row = Some(ix);
                }
            }
            CoreEvent::ArenaLeavesDevice {
                window_id,
                request,
                columns,
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                // An answer to an earlier request must not bring up a later one.
                let is_own = |command: &mut AppCommand| match (&request, command) {
                    (
                        ArenaRequest::Run {
                            conversation_id,
                            prompt,
                        },
                        AppCommand::RunArenaFromConversation {
                            conversation_id: sent_from,
                            prompt: sent,
                            ..
                        },
                    ) => conversation_id == sent_from && prompt == sent,
                    (
                        ArenaRequest::Retry { session_id },
                        AppCommand::RetryArenaColumn {
                            session_id: sent_for,
                            column_index,
                            ..
                        },
                    ) => session_id == sent_for && columns == [*column_index],
                    _ => false,
                };
                if let Some(command) = self.submitted_arena_command.take_if(is_own) {
                    self.pending_arena_leave = Some(PendingArenaLeave {
                        command,
                        columns,
                        slots: self.arena_slots.clone(),
                    });
                }
            }
            CoreEvent::ArenaStarted { window_id, session } => {
                // Every window lists the run, so that it can be stopped from any of them, also
                // after its own window has closed.
                if let Some(rows) = &mut self.arena_history.sessions
                    && rows.iter().all(|row| row.id != session.id)
                {
                    rows.insert(0, ArenaSessionSummary::new(&session, true));
                }
                if window_id != self.window_id {
                    return effect;
                }
                self.expanded_arena_error_details.clear();
                self.submitted_arena_command.take_if(|sent| {
                    matches!(sent, AppCommand::RunArenaFromConversation { prompt, .. }
                        if *prompt == session.prompt)
                });
                if self.arena_slots.len() != session.columns.len()
                    || self
                        .arena_slots
                        .iter()
                        .zip(session.columns.iter())
                        .any(|(s, c)| {
                            s.provider_kind != c.provider_kind
                                || s.model_id != c.model_id
                                || (c.provider_id.is_some() && s.provider_id != c.provider_id)
                        })
                {
                    self.arena_slots = session
                        .columns
                        .iter()
                        .map(|col| ArenaTarget {
                            provider_id: col.provider_id.or_else(|| {
                                self.card_for_unnamed_model(col.provider_kind, &col.model_id)
                                    .map(|c| c.id)
                            }),
                            provider_kind: col.provider_kind,
                            model_id: col.model_id.clone(),
                            params: col.params.clone(),
                        })
                        .collect();
                    // This run was configured elsewhere, so keep the parameters it used.
                    self.pin_arena_params_from_session(&session);
                }
                self.announce_start(
                    AnnouncedAction::Arena(session.id),
                    format!(
                        "Arena started: {} responding",
                        count_label(session.columns.len() as u64, "model", "models")
                    ),
                );
                self.sync_arena_blind_for_session(&session);
                self.arena_session = Some(*session);
                self.arena_param_editor = None;
                self.arena_history.open = false;
                self.arena_leaderboard.open = false;
                self.mark_seen(ActivitySource::Arena);
                // A late reply to an earlier request must not replace this run.
                self.arena_history.pending_reopen = None;
                self.invalidate_arena_text_cache();
                self.mode = AppMode::Arena;
            }
            CoreEvent::ArenaSessionsListed {
                window_id,
                sessions,
                has_more,
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                self.arena_history.sessions = Some(sessions);
                self.arena_history.has_more = has_more;
                self.arena_history.load_failed = false;
            }
            CoreEvent::ArenaSessionsListFailed { window_id } => {
                if window_id == self.window_id {
                    self.arena_history.load_failed = true;
                }
            }
            CoreEvent::ArenaSessionLoaded {
                window_id,
                session,
                context_message_count,
            } => {
                if window_id == self.window_id
                    && self.arena_history.pending_reopen == Some(session.id)
                    && !self.is_arena_streaming()
                {
                    self.expanded_arena_error_details.clear();
                    self.reopen_arena_session(*session, context_message_count);
                }
            }
            CoreEvent::ArenaSessionDeleted { session_id } => {
                if let Some(sessions) = &mut self.arena_history.sessions {
                    sessions.retain(|s| s.id != session_id);
                }
                if self.arena_history.confirm_delete == Some(session_id) {
                    self.arena_history.confirm_delete = None;
                }
                if self
                    .arena_session
                    .as_ref()
                    .is_some_and(|s| s.id == session_id)
                {
                    // Keep the columns ready for another run, but stop showing deleted output.
                    self.arena_slots = self.resolved_arena_targets();
                    self.arena_slots_customized = true;
                    self.arena_session = None;
                    self.expanded_arena_error_details.clear();
                    self.clear_arena_blind_session_state();
                    self.invalidate_arena_text_cache();
                }
            }
            CoreEvent::ArenaLeaderboard { leaderboard } => {
                self.arena_leaderboard.data = Some(leaderboard);
                self.arena_leaderboard.load_failed = false;
            }
            CoreEvent::ArenaLeaderboardFailed => {
                self.arena_leaderboard.load_failed = true;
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
            CoreEvent::ArenaAttachmentAdded {
                session_id,
                column_index,
                attachment,
            } => {
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                {
                    let _ = session.push_attachment(column_index, *attachment);
                }
            }
            CoreEvent::ArenaTextWasReasoning {
                session_id,
                column_index,
            } => {
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                {
                    session.move_text_to_reasoning(column_index);
                    self.mark_arena_column_content_dirty(column_index);
                }
            }
            CoreEvent::ArenaColumnFinished {
                session_id,
                column_index,
                usage,
                latency,
                cost_usd,
                pricing,
                status,
                error_kind,
            } => {
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                    && let Some(col) = session.columns.get_mut(column_index)
                {
                    let was_in_progress = col.status.is_in_progress();
                    let is_error = matches!(status, MessageStatus::Error(_));
                    col.usage = usage;
                    col.latency = latency;
                    col.cost_usd = cost_usd;
                    col.pricing = pricing;
                    col.status = status;
                    col.error_kind = if is_error { error_kind } else { None };
                    if !is_error {
                        self.expanded_arena_error_details.remove(&column_index);
                    }
                    if is_error && session.winner == Some(column_index) {
                        session.winner = None;
                        session.winner_blind = false;
                        // Identities were already revealed when the vote was cast.
                        self.arena_blind_revealed = true;
                    }
                    if was_in_progress {
                        effect.activity = self.track_arena_column_ended();
                        // The notice about a failed run is announced itself. It is shown unless
                        // the Arena is on screen.
                        let has_notice = effect.activity
                            == Some(ActivityEvent::ArenaEnded { failed: true })
                            && self.shown_source() != Some(ActivitySource::Arena);
                        if !has_notice {
                            self.announce_arena_finished();
                        }
                    }
                }
            }
            CoreEvent::ArenaRunEnded { session_id } => {
                // A history list fetched while this run was live still has its row locked.
                if let Some(row) = self
                    .arena_history
                    .sessions
                    .iter_mut()
                    .flatten()
                    .find(|row| row.id == session_id)
                {
                    row.is_running = false;
                }
            }
            CoreEvent::ArenaColumnRestarted {
                session_id,
                column_index,
                column,
            } => {
                self.submitted_arena_command.take_if(|sent| {
                    matches!(sent, AppCommand::RetryArenaColumn { session_id: id, column_index: index, .. }
                        if (*id, *index) == (session_id, column_index))
                });
                // The Stop button in the list of every window depends on this.
                if let Some(row) = self
                    .arena_history
                    .sessions
                    .iter_mut()
                    .flatten()
                    .find(|row| row.id == session_id)
                {
                    row.is_running = true;
                }
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                    && let Some(slot) = session.columns.get_mut(column_index)
                {
                    *slot = *column;
                    self.expanded_arena_error_details.remove(&column_index);
                    if session.winner == Some(column_index) {
                        session.winner = None;
                        session.winner_blind = false;
                        // Identities were already revealed when the vote was cast.
                        self.arena_blind_revealed = true;
                    }
                    self.mark_arena_column_content_dirty(column_index);
                    self.mark_arena_column_model_dirty(column_index);
                }
            }
            CoreEvent::BranchesAdded {
                conversation_id,
                messages,
                active_leaf,
            } => {
                if let Some(tree) = &mut self.active_tree
                    && tree.conversation().id == conversation_id
                {
                    let parents: HashSet<Option<MessageId>> =
                        messages.iter().map(|m| m.parent_id).collect();
                    if let Err(err) = tree.insert_branches(messages, active_leaf) {
                        tracing::warn!(error = %err, "could not add branches to the open chat");
                    }
                    let affected_rows: Vec<MessageId> = parents
                        .into_iter()
                        .flat_map(|parent| tree.children_of(parent).to_vec())
                        .collect();
                    self.rebuild_active_path_cache();
                    self.refresh_in_chat_find_matches();
                    if active_leaf.is_some() {
                        self.reconcile_artifact_pane_for_active_branch();
                        effect.reset_scroller = Some(self.active_message_count());
                        effect.scroll_to_end = true;
                    } else {
                        // Only the branch switchers of existing siblings changed.
                        for id in affected_rows {
                            if let Some(ix) = self.active_row_index(id) {
                                effect.push_remeasure_row(ix);
                            }
                        }
                    }
                }
            }
            CoreEvent::ArenaWinnerPicked {
                session_id,
                column_index,
                blind,
            } => {
                let was_hidden = self.is_arena_blind_hidden();
                if let Some(session) = &mut self.arena_session
                    && session.id == session_id
                {
                    let _ = session.pick_winner_with_blind(column_index, blind);
                    if was_hidden && !self.is_arena_blind_hidden() {
                        self.announce_arena_blind_revealed();
                    }
                }
            }
            CoreEvent::ReplyRated { reply, rating } => {
                if let Some(editor) = self
                    .rating_note_editor
                    .as_mut()
                    .filter(|editor| editor.reply == reply)
                {
                    match &rating {
                        Some(rating) => editor.thumb = rating.thumb,
                        None => self.rating_note_editor = None,
                    }
                }
                if let Some(row_ix) = self.rated_row(reply) {
                    effect.push_remeasure_row(row_ix);
                }
                match reply {
                    RatedReply::Message {
                        conversation_id,
                        message_id,
                    } => {
                        if let Some(tree) = &mut self.active_tree
                            && tree.conversation().id == conversation_id
                        {
                            tree.set_rating(message_id, rating);
                        }
                    }
                    RatedReply::ArenaColumn {
                        session_id,
                        column_index,
                    } => {
                        if let Some(session) = &mut self.arena_session
                            && session.id == session_id
                        {
                            session.set_rating(column_index, rating);
                        }
                    }
                }
            }
            CoreEvent::RatingSummaryUpdated { period, by_model } => {
                self.rating_summaries.insert(period, by_model);
            }
            CoreEvent::QuickAskDelta {
                window_id,
                request_id,
                text_delta,
                reasoning_delta,
            } => {
                if self.owns_quick_ask_request(window_id, request_id) {
                    self.quick_ask.response.push_str(&text_delta);
                    if let Some(delta) = reasoning_delta.filter(|d| !d.is_empty()) {
                        self.quick_ask
                            .reasoning
                            .get_or_insert_with(String::new)
                            .push_str(&delta);
                    }
                    self.quick_ask.is_streaming = true;
                    self.quick_ask.clear_error();
                } else if self.stopped_quick_ask_request(window_id, request_id) {
                    self.quick_ask.response.push_str(&text_delta);
                    if let Some(delta) = reasoning_delta.filter(|d| !d.is_empty()) {
                        self.quick_ask
                            .reasoning
                            .get_or_insert_with(String::new)
                            .push_str(&delta);
                    }
                } else if let Some(entry) = self
                    .quick_ask
                    .find_stopped_history_entry_mut(window_id, request_id)
                {
                    entry.response.push_str(&text_delta);
                    if let Some(delta) = reasoning_delta.filter(|d| !d.is_empty()) {
                        entry
                            .reasoning
                            .get_or_insert_with(String::new)
                            .push_str(&delta);
                    }
                }
            }
            CoreEvent::QuickAskTextWasReasoning {
                window_id,
                request_id,
            } => {
                if self.owns_quick_ask_request(window_id, request_id)
                    || self.stopped_quick_ask_request(window_id, request_id)
                {
                    move_text_to_reasoning(
                        &mut self.quick_ask.response,
                        &mut self.quick_ask.reasoning,
                        0,
                    );
                } else if let Some(entry) = self
                    .quick_ask
                    .find_stopped_history_entry_mut(window_id, request_id)
                {
                    move_text_to_reasoning(&mut entry.response, &mut entry.reasoning, 0);
                }
            }
            CoreEvent::QuickAskCompleted {
                window_id,
                request_id,
                usage,
                latency,
                pricing,
                status,
            } => {
                if self.owns_quick_ask_request(window_id, request_id) {
                    self.quick_ask.is_streaming = false;
                    self.quick_ask.active_request_id = None;
                    self.quick_ask.response_status = Some(status.clone());
                    let model = self.quick_ask_model_short_name();
                    self.announce_response_end(&status, &model);
                    if usage.is_some() {
                        self.quick_ask.usage = usage;
                    }
                    if latency.is_some() {
                        self.quick_ask.latency = latency;
                    }
                    self.quick_ask.pricing = pricing;
                    // An `EndedEarly` notice is drawn from `response_status`, so it stays with the
                    // answer when `error` is cleared or replaced.
                    if let MessageStatus::Error(err) = status {
                        self.quick_ask.set_error(Some(err), None);
                    }
                } else if let Some(entry) = self
                    .quick_ask
                    .find_stopped_history_entry_mut(window_id, request_id)
                {
                    entry.stopped_request = None;
                    if usage.is_some() {
                        entry.usage = usage;
                    }
                    if latency.is_some() {
                        entry.latency = latency;
                    }
                    if pricing.is_some() {
                        entry.pricing = pricing;
                    }
                    if let MessageStatus::Error(err) = &status {
                        entry.error = Some(err.clone());
                        entry.error_kind = None;
                    }
                    entry.response_status = Some(status);
                }
            }
            CoreEvent::QuickAskError {
                window_id,
                request_id,
                error,
                error_kind,
            } => {
                if self.owns_quick_ask_request(window_id, request_id) {
                    self.quick_ask.is_streaming = false;
                    self.quick_ask.active_request_id = None;
                    self.quick_ask.response_status = Some(MessageStatus::Error(error.clone()));
                    self.announce_error(format!("Quick Ask error: {error}"));
                    self.quick_ask.set_error(Some(error), error_kind);
                } else if let Some(entry) = self
                    .quick_ask
                    .find_stopped_history_entry_mut(window_id, request_id)
                {
                    entry.stopped_request = None;
                }
            }
            CoreEvent::QuickAskTriggered => {
                effect.open_quick_ask = true;
            }
            CoreEvent::ToolApprovalRequested {
                conversation_id,
                message_id,
                tool_call,
            } => {
                effect.activity = self.track_tool_call(
                    conversation_id,
                    message_id,
                    tool_call.id,
                    &tool_call.approval,
                );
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
                // Only a request makes a call wait, so an update can only settle it.
                if tool_call.approval != ToolApprovalState::Pending {
                    self.staged_always_allow.remove(&tool_call.id);
                    let _ = self.track_tool_call(
                        conversation_id,
                        message_id,
                        tool_call.id,
                        &tool_call.approval,
                    );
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
            CoreEvent::TokensMeasured(measurement) => self.context_gauge.apply(measurement),
            CoreEvent::McpServersUpdated { servers, tools } => {
                self.mcp_servers = servers;
                self.mcp_tools = tools;
                // An open edit form may show a server that this changed or removed.
                effect.sync_secret_store_placeholders = true;
            }
            CoreEvent::McpPausedServersUpdated { server_ids } => {
                self.mcp_paused_servers = server_ids;
            }
            CoreEvent::McpCatalogUpdated { catalog } => {
                self.mcp_catalog = catalog;
            }
            // `ShaleRootView` consumes these replies because they edit its inputs.
            CoreEvent::McpContextReady { .. }
            | CoreEvent::McpContextFailed { .. }
            | CoreEvent::McpCompletionsReady { .. } => {}
            CoreEvent::McpAuthUpdated { servers } => {
                self.mcp_auth = servers;
            }
            CoreEvent::McpElicitationsUpdated { requests } => {
                self.elicitations = requests;
            }
            CoreEvent::SearchResults {
                window_id,
                request_seq,
                query,
                hits,
                elapsed_ms,
                offset,
                has_more,
                query_truncated,
            } => {
                if window_id != self.window_id
                    || request_seq < self.search_request_seq
                    || request_seq < self.last_applied_search_seq
                {
                    return effect;
                }
                if offset > 0 && (query != self.search_query || offset != self.search_next_offset) {
                    self.search_loading_more = false;
                    return effect;
                }
                let selected = (offset == 0 && std::mem::take(&mut self.search_is_repeat))
                    .then(|| self.displayed_search_hits())
                    .and_then(|shown| {
                        let hit = shown.get(self.global_search_selected)?;
                        Some((hit.conversation_id, hit.message_id))
                    });
                self.last_applied_search_seq = request_seq;
                self.search_query = query;
                if offset == 0 {
                    self.search_next_offset = hits.len();
                    self.search_hits = hits;
                } else {
                    let raw_len = hits.len();
                    let seen: HashSet<(ConversationId, Option<MessageId>)> = self
                        .search_hits
                        .iter()
                        .map(|hit| (hit.conversation_id, hit.message_id))
                        .collect();
                    self.search_hits.extend(
                        hits.into_iter()
                            .filter(|hit| !seen.contains(&(hit.conversation_id, hit.message_id))),
                    );
                    self.search_next_offset = offset.saturating_add(raw_len);
                }
                self.search_has_more = has_more;
                self.search_loading_more = false;
                self.search_query_truncated = query_truncated;
                self.search_elapsed_ms = elapsed_ms;
                self.search_results_incomplete =
                    self.search_index_status != SearchIndexStatus::Ready;
                if let Some(selected) = selected {
                    self.global_search_selected = self
                        .displayed_search_hits()
                        .iter()
                        .position(|hit| (hit.conversation_id, hit.message_id) == selected)
                        .unwrap_or(0);
                }
            }
            CoreEvent::SearchConversationHits {
                window_id,
                request_seq: _,
                group_seq,
                conversation_id,
                hits,
                offset,
                has_more,
            } => {
                if window_id != self.window_id || group_seq != self.search_group_seq {
                    return effect;
                }
                let Some(group) = self.expanded_search_groups.get_mut(&conversation_id) else {
                    return effect;
                };
                if offset > 0 && offset != group.next_offset {
                    group.loading = false;
                    return effect;
                }
                let raw_len = hits.len();
                if offset == 0 {
                    group.hits = hits;
                    group.next_offset = raw_len;
                } else {
                    let seen: HashSet<(ConversationId, Option<MessageId>)> = group
                        .hits
                        .iter()
                        .map(|hit| (hit.conversation_id, hit.message_id))
                        .collect();
                    group.hits.extend(
                        hits.into_iter()
                            .filter(|hit| !seen.contains(&(hit.conversation_id, hit.message_id))),
                    );
                    group.next_offset = offset.saturating_add(raw_len);
                }
                group.has_more = has_more;
                group.loading = false;
            }
            CoreEvent::SearchIndexStatusChanged { status } => {
                self.search_index_status = status;
                if status != SearchIndexStatus::Ready {
                    self.search_results_incomplete = true;
                } else if self.search_results_incomplete {
                    if self.search_query.trim().is_empty() {
                        self.search_results_incomplete = false;
                    } else {
                        effect.repeat_global_search = true;
                    }
                }
            }
            CoreEvent::SearchFailed {
                window_id,
                request_seq,
                group_seq,
                message,
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                if let Some(gseq) = group_seq {
                    if gseq != self.search_group_seq {
                        return effect;
                    }
                } else {
                    if request_seq < self.search_request_seq {
                        return effect;
                    }
                    self.search_loading_more = false;
                }
                for group in self.expanded_search_groups.values_mut() {
                    group.loading = false;
                }
                self.push_notification(NotificationLevel::Error, "Search Failed", message);
            }
            CoreEvent::ModelsUpdated {
                provider_id,
                provider,
                models,
            } => {
                let model_count = models.len();
                if let Some(pid) = provider_id {
                    self.update_discovered_models(pid, &models);
                    self.models_by_provider_id.insert(pid, models.clone());
                    // A refresh replaces the saved answers in the engine as well. An old
                    // "text-only" must not hold images back once the provider stops saying so.
                    self.saved_model_vision.remove(&pid);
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
                self.invalidate_model_picker_catalog();
                self.refresh_conversation_selection();
                self.sync_active_model();
                self.resolve_refresh_models_toast_on_update(provider_id, provider, model_count);
                self.sync_default_arena_slots();
            }
            CoreEvent::LocalModelsListed {
                provider_id,
                models,
            } => {
                self.update_pending_model_delete(provider_id, &models);
                self.local_models
                    .entry(provider_id)
                    .or_default()
                    .set_installed(models);
            }
            CoreEvent::LocalModelsListFailed { provider_id, error } => self
                .local_models
                .entry(provider_id)
                .or_default()
                .set_list_error(error),
            CoreEvent::LocalModelPullProgressed {
                provider_id,
                model,
                progress,
            } => self
                .local_models
                .entry(provider_id)
                .or_default()
                .set_download(model, progress),
            CoreEvent::LocalModelPullEnded {
                provider_id,
                model,
                outcome,
            } => self
                .local_models
                .entry(provider_id)
                .or_default()
                .end_download(model, outcome),
            CoreEvent::ModelVisionSupportLoaded { support } => {
                self.saved_model_vision = support;
            }
            CoreEvent::ToolRefusalsUpdated { refusals } => self.tool_refusals = refusals,
            CoreEvent::ProvidersUpdated {
                providers,
                configured_keys,
                configured_provider_ids,
                session_only_provider_ids,
            } => {
                let shown_prices: HashMap<ProviderId, [String; 2]> = self
                    .providers
                    .iter()
                    .map(|card| (card.id, self.provider_price_texts(card)))
                    .collect();
                self.providers = providers;
                self.close_outdated_model_delete();
                let first_report = !std::mem::replace(&mut self.providers_loaded, true);
                self.configured_keys = configured_keys;
                self.configured_provider_ids = configured_provider_ids;
                self.session_only_provider_ids = session_only_provider_ids;
                self.invalidate_model_picker_catalog();
                self.without_choice(Self::link_scanned_selection);
                effect.persist_preferences = self.without_choice(|state| {
                    state.with_default_selection(Self::repair_active_provider_id)
                });
                self.without_choice(Self::adopt_local_promise_of_default);
                self.refresh_conversation_selection();
                self.sync_active_model();
                if first_report {
                    self.reset_default_arena_slots();
                } else {
                    self.sync_default_arena_slots();
                }
                effect.sync_provider_urls = true;
                // A price belongs to an address, so a new address can show or hide it. The
                // preferences often arrive before the real cards. Without a change, the fields
                // stay as they are, because the user may be typing in them.
                effect.sync_provider_prices = self.providers.iter().any(|card| {
                    shown_prices
                        .get(&card.id)
                        .is_some_and(|shown| *shown != self.provider_price_texts(card))
                });
            }
            CoreEvent::ProviderKeysUnreadable { provider_ids } => {
                // `ProvidersUpdated` follows and applies it.
                self.unreadable_key_provider_ids = provider_ids;
            }
            CoreEvent::PresetsUpdated {
                presets,
                active_preset_id,
            } => {
                effect.persist_preferences = self.replace_presets(presets, active_preset_id);
                effect.sync_model_params = true;
            }
            CoreEvent::PresetNotSaved { preset } => {
                // Every window gets this event, but only one has sent the preset.
                if let Some(index) = self.submitted_presets.iter().position(|p| *p == preset) {
                    effect.unsaved_preset = Some(self.submitted_presets.remove(index));
                }
            }
            CoreEvent::StoredDataUnreadable { data, reason } => {
                self.note_unreadable_data(data, reason);
            }
            CoreEvent::PromptTemplatesUpdated { templates } => {
                self.prompt_library = PromptLibrary::from_templates(templates);
                // Another window may replace a prompt command with a different template while this
                // dialog is open; confirming would delete the new template by command slug.
                if matches!(
                    &self.pending_delete,
                    Some(PendingDelete {
                        target: DeleteTarget::PromptTemplate {
                            template_id,
                            command,
                        },
                        ..
                    }) if self
                        .prompt_library
                        .get(command)
                        .is_some_and(|tpl| tpl.id != *template_id)
                ) {
                    self.pending_delete = None;
                }
            }
            CoreEvent::PreferencesNotSaved => self.budget_awaiting_confirmation = None,
            CoreEvent::PreferencesLoaded { mut preferences } => {
                preferences.sanitize();
                let previously_loaded = self
                    .last_loaded_preferences
                    .replace(Box::new(preferences.clone()));
                self.unconfirmed_preferences.retain(|pending| {
                    let change = &pending.change;
                    match pending.progress {
                        PreferenceSaveProgress::Waiting => true,
                        PreferenceSaveProgress::Sent => !change.is_applied_in(&preferences),
                        // Only an unchanged stored value leaves the unsaved one in place.
                        PreferenceSaveProgress::Failed => {
                            !change.is_applied_in(&preferences)
                                && previously_loaded.as_deref().is_some_and(|previous| {
                                    change.value_in(previous).is_applied_in(&preferences)
                                })
                        }
                    }
                });
                for pending in &self.unconfirmed_preferences {
                    pending.change.apply_to(&mut preferences);
                }
                let keeps_stand_in = self.keeps_stand_in_over(&preferences);
                self.language = preferences.language;
                self.send_mode = preferences.send_mode;
                self.load_theme_choice(&preferences);
                self.ui_font_scale = preferences.ui_font_scale;
                self.prose_size_px = preferences.prose_size_px;
                self.code_size_px = preferences.code_size_px;
                self.line_height = preferences.line_height;
                self.compact_density = preferences.compact_density;
                self.show_perf_chip = preferences.show_perf_chip;
                self.show_timestamps = preferences.show_timestamps;
                let hydrate_window = !self.multi_window_scoped || !self.preferences_hydrated;
                if hydrate_window {
                    self.sidebar_collapsed = preferences.sidebar_collapsed;
                    // The saved value leaves out a collapse that only makes room for
                    // the artifact pane, so keep that one while it lasts.
                    self.inspector_collapsed = preferences.inspector_collapsed
                        || self.artifact_pane.restore_inspector_on_close;
                    self.artifact_pane.open = preferences.artifact_pane_open;
                    self.artifact_pane
                        .set_width(preferences.artifact_pane_width_px);
                }
                let first_load = !self.preferences_hydrated;
                self.preferences_hydrated = true;
                self.preference_states_before_hydration.clear();
                self.reduced_motion = preferences.reduced_motion;
                self.always_visible_focus_rings = preferences.always_visible_focus_rings;
                self.monthly_budget_usd = preferences.monthly_budget_usd;
                self.budget_warning_pct = preferences.budget_warning_pct;
                self.response_header_timeout_secs = preferences.response_header_timeout_secs;
                self.max_tool_rounds = preferences.max_tool_rounds;
                self.auto_context_mode = preferences.auto_context_mode;
                self.auto_compact_threshold_pct = preferences.auto_compact_threshold_pct;
                self.ollama = preferences.ollama.clone();
                self.confirm_over_budget_send = preferences.confirm_over_budget_send;
                effect.sync_provider_prices = self.provider_prices != preferences.provider_prices;
                self.provider_prices = preferences.provider_prices.clone();
                self.auto_title_mode = preferences.auto_title_mode;
                self.auto_title_conversations = preferences.auto_title_mode != AutoTitleMode::Off;
                self.notification_duration = preferences.notification_duration;
                self.system_notifications = preferences.system_notifications;
                self.check_updates_on_startup = preferences.check_updates_on_startup;
                self.knowledge_rag_enabled = preferences.knowledge_rag_enabled;
                self.global_quick_ask_shortcut = preferences.global_quick_ask_shortcut.clone();
                let keybindings_changed = first_load || self.keybindings != preferences.keybindings;
                self.keybindings = preferences.keybindings.clone();
                self.keep_in_tray = preferences.keep_in_tray;
                self.restore_last_conversation = preferences.restore_last_conversation;
                // An active backend has reported the shortcut that really works,
                // which a desktop portal or a refused preference can change.
                if self.global_hotkey_status.state != GlobalHotkeyState::Active {
                    self.global_hotkey_status.shortcut =
                        format_global_shortcut_display(&self.global_quick_ask_shortcut);
                }
                self.knowledge_embeddings = preferences.knowledge_embeddings.clone();
                self.web_search = preferences.web_search.clone();
                self.voice = preferences.voice.clone();
                self.always_allow_tools = preferences
                    .always_allow_tools
                    .iter()
                    .filter(|key| parse_scoped_tool_key(key).is_some())
                    .cloned()
                    .collect();
                let stored = ChatSettings::stored(&preferences);
                // The stored model and parameters are only where a new window starts: this
                // may be the echo of a choice that the user made in another window.
                if hydrate_window {
                    // Preferences hold the default for new chats. An open chat keeps its own.
                    effect.persist_preferences = self.with_default_selection(|state| {
                        // If a stand-in stays, the stored default is the one that it replaces, and
                        // only the parameters are news.
                        if !keeps_stand_in {
                            state.default_stand_in =
                                StandIn::saved(preferences.active_model_is_stand_in);
                            state.restore_provider_id(&preferences);
                            state
                                .active_scanned_url
                                .clone_from(&preferences.active_scanned_url);
                            state.active_provider = preferences.active_provider;
                            state
                                .active_model_id
                                .clone_from(&preferences.active_model_id);
                            state.link_scanned_selection();
                        }
                        state.model_params.clone_from(&preferences.model_params);
                        state.local_promise_was_adopted = false;
                        state.repair_active_provider_id()
                    });
                    self.saved_chat_settings = Some(self.chat_settings());
                    self.default_chat_settings = self.saved_chat_settings.clone();
                    self.without_choice(Self::adopt_local_promise_of_default);
                    self.refresh_conversation_selection();
                    effect.sync_model_params = true;
                    self.sync_active_model();
                } else {
                    self.default_chat_settings = Some(stored);
                }
                self.preferences_base = self.to_preferences();
                self.sync_default_arena_slots();
                effect.apply_preferences_theme = true;
                effect.apply_keybindings = keybindings_changed;
                effect.sync_send_mode = Some(self.send_mode);
                effect.sync_monthly_budget = Some(self.monthly_budget_usd);
                // Older settings can still arrive between the request and its answer.
                if self
                    .budget_awaiting_confirmation
                    .take_if(|budget| (*budget - preferences.monthly_budget_usd).abs() < 1e-6)
                    .is_some()
                {
                    self.push_notification(
                        NotificationLevel::Success,
                        "Budget updated",
                        format!(
                            "Monthly budget set to {}",
                            crate::theme::format_usd(self.monthly_budget_usd)
                        ),
                    );
                }
                effect.sync_knowledge_embeddings = true;
                effect.sync_web_search = true;
                effect.sync_voice = true;
            }
            CoreEvent::AlwaysAllowChanged {
                granted,
                unsaved_revocations,
            } => {
                self.always_allow_tools = granted.into_iter().collect();
                self.unsaved_always_allow_revocations = unsaved_revocations.into_iter().collect();
            }
            CoreEvent::PreferenceChangeFailed { change } => {
                // Every window hears this, and an edit made since then has its own answer.
                for pending in &mut self.unconfirmed_preferences {
                    if pending.progress == PreferenceSaveProgress::Sent && pending.change == change
                    {
                        pending.progress = PreferenceSaveProgress::Failed;
                    }
                }
            }
            CoreEvent::WebSearchKeysUpdated {
                configured,
                session_only,
            } => {
                self.web_search_keys = configured;
                self.session_only_web_search_keys = session_only;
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
                        semantic_chunk_count: f
                            .semantic_chunk_count
                            .map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
                        enabled: f.enabled,
                        index_report: f.index_report,
                        index_state: f.index_state,
                        last_indexed_at: f.last_indexed_at,
                        storage_bytes: f.storage_bytes,
                    })
                    .collect();
                // Confirmed in another window or added from Settings meanwhile.
                let registered = &self.knowledge_folders;
                self.pending_folder_proposals
                    .retain(|proposal| !registered.iter().any(|f| f.path == proposal.path));
            }
            CoreEvent::KnowledgeFolderProposed {
                window_id,
                proposal,
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                match self
                    .pending_folder_proposals
                    .iter_mut()
                    .find(|pending| pending.path == proposal.path)
                {
                    Some(pending) => *pending = proposal,
                    None => self.pending_folder_proposals.push(proposal),
                }
            }
            CoreEvent::KnowledgeIndexProgress {
                folder_id,
                done,
                total,
            } => {
                self.knowledge_index_progress
                    .insert(folder_id, KnowledgeIndexProgress { done, total });
            }
            CoreEvent::KnowledgeIndexEnded { folder_id } => {
                self.knowledge_index_progress.remove(&folder_id);
            }
            CoreEvent::KnowledgeIndexesRunning { indexes } => {
                self.knowledge_index_progress = indexes
                    .into_iter()
                    .map(|run| {
                        let progress = KnowledgeIndexProgress {
                            done: run.done,
                            total: run.total,
                        };
                        (run.folder_id, progress)
                    })
                    .collect();
            }
            CoreEvent::ConversationKnowledgeOverridesUpdated { overrides } => {
                self.conversation_knowledge_overrides.clear();
                for entry in overrides {
                    self.conversation_knowledge_overrides
                        .entry(entry.conversation_id)
                        .or_default()
                        .insert(entry.folder_id, entry.enabled);
                }
            }
            CoreEvent::KnowledgeDisclosureRequired { provider_name } => {
                // No timeout: this stays until the user closes it.
                self.upsert_keyed_notification(
                    KNOWLEDGE_DISCLOSURE_TOAST_KEY,
                    NotificationLevel::Warning,
                    "Knowledge Excerpts Leave This Device",
                    format!(
                        "Matching excerpts from the knowledge folders that are on in a chat are sent to {provider_name} with your messages. To stop this in every chat, turn off Local knowledge. The composer changes folders only for the open chat. Settings > Data sets the default for all chats."
                    ),
                    None,
                );
            }
            CoreEvent::SchemaChangedUnderneath { found, supported } => {
                self.schema_updated_restart_required = Some((found, supported));
                self.upsert_keyed_notification(
                    SCHEMA_UPDATED_TOAST_KEY,
                    NotificationLevel::Error,
                    "Shale Updated",
                    "Shale was updated, restart to continue.",
                    None,
                );
            }
            CoreEvent::KnowledgeFolderIndexed {
                folder_id,
                doc_count,
                chunk_count,
                ..
            } => {
                if let Some(folder) = self
                    .knowledge_folders
                    .iter_mut()
                    .find(|f| f.id == folder_id)
                {
                    folder.indexed_files = usize::try_from(doc_count).unwrap_or(usize::MAX);
                    folder.chunk_count = usize::try_from(chunk_count).unwrap_or(usize::MAX);
                    // Coverage of the whole folder follows in `KnowledgeFoldersUpdated`.
                    folder.semantic_chunk_count = None;
                }
            }
            CoreEvent::KnowledgeCitationsLoaded {
                conversation_id,
                message_id,
                citations,
            } => {
                if self.active_tree.as_ref().is_some_and(|tree| {
                    tree.conversation().id == conversation_id && tree.get(message_id).is_none()
                }) {
                    // The message was deleted while its files were being checked.
                    return effect;
                }
                let mapped: Vec<KnowledgeCitation> =
                    citations.into_iter().map(KnowledgeCitation::from).collect();
                let evicted_active =
                    self.insert_message_citations(conversation_id, message_id, mapped);
                if self
                    .active_tree
                    .as_ref()
                    .is_some_and(|tree| tree.conversation().id == conversation_id)
                    && let Some(ix) = self.active_row_index(message_id)
                {
                    effect.push_remeasure_row(ix);
                }
                for evicted_id in evicted_active {
                    if let Some(evicted_ix) = self.active_row_index(evicted_id) {
                        effect.push_remeasure_row(evicted_ix);
                    }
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
                self.indexed_file_match_keys = files
                    .iter()
                    .map(|file| IndexedFileMatchKeys {
                        relative_path: fold_for_match(&file.relative_path),
                        folder_name: fold_for_match(&file.folder_name),
                    })
                    .collect();
                self.indexed_files = files;
            }
            // The root view has already turned away files for another window or chat.
            CoreEvent::ContextAttachmentReady {
                window_id,
                attachment,
                source_url,
                ..
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                // A page belongs to the composer contents that asked for it, which Edit & Branch
                // may have set aside or discarded while the page was loading.
                let limits = self.active_request_limits();
                match source_url {
                    Some(url) => {
                        if let Some(draft) = self
                            .stashed_composer_draft
                            .as_mut()
                            .filter(|draft| draft.pending_url_fetches.contains(&url))
                        {
                            draft.pending_url_fetches.retain(|u| u != &url);
                            match limits.check_new_attachment(&draft.attachments, &attachment) {
                                Ok(()) => draft.attachments.push(attachment),
                                Err(refusal) => {
                                    self.notify_attachment_refused(attachment.name, refusal);
                                }
                            }
                        } else if self.pending_url_fetches.contains(&url) {
                            self.pending_url_fetches.retain(|u| u != &url);
                            self.attach_to_composer(attachment);
                        }
                    }
                    None => {
                        self.attach_to_composer(attachment);
                    }
                }
            }
            CoreEvent::ContextAttachmentFailed {
                window_id,
                label,
                error,
                source_url,
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                if let Some(url) = source_url {
                    self.pending_url_fetches.retain(|u| u != &url);
                    if let Some(draft) = self.stashed_composer_draft.as_mut() {
                        draft.pending_url_fetches.retain(|u| u != &url);
                    }
                    self.push_notification(NotificationLevel::Warning, "URL Context Error", error);
                } else {
                    self.push_notification(
                        NotificationLevel::Warning,
                        "Attachment Skipped",
                        format!("{label}: {error}"),
                    );
                }
            }
            CoreEvent::DictationUpdated { session_id, status } => {
                self.apply_dictation_status(session_id, status, &mut effect);
            }
            CoreEvent::ReadAloudUpdated {
                session_id,
                message_id,
                status,
            } => self.apply_read_aloud_status(session_id, message_id, status),
            CoreEvent::AudioModelsListed {
                capability, models, ..
            } => {
                self.audio_models.insert(capability, models);
            }
            CoreEvent::UpdateCheckCompleted { status } => {
                self.update_check_result = Some(status.clone());
                self.update_download_status = None;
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
            CoreEvent::UpdateDownloadUpdated { status } => {
                self.update_download_status = Some(status);
            }
            CoreEvent::GlobalHotkeyStatusUpdated { status } => {
                if status.state == GlobalHotkeyState::Error {
                    if let Some(diag) = status.diagnostic.as_deref()
                        && self.global_shortcut_conflict.as_deref() != Some(diag)
                    {
                        self.announce_global_shortcut_conflict(diag);
                    }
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
                self.invalidate_model_picker_catalog();
                self.local_runtimes_probed = true;
                self.sync_active_model();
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
            CoreEvent::HtmlExportReported { report } => {
                self.apply_html_export_report(report);
            }
            CoreEvent::ImportCompleted { summary } => {
                // The engine follows only the newest selection, so a reload must not
                // replace a chat that was just clicked or is being created.
                let creating = self.pending_create_request_id.is_some();
                effect.reload_conversation = self
                    .pending_conversation_id
                    .or_else(|| self.active_tree.as_ref().map(|t| t.conversation().id))
                    .filter(|id| !creating && summary.merged_conversations.contains(id));
                self.last_import_summary = Some(summary);
            }
            CoreEvent::DatabaseRestoreChanged { prepared } => {
                self.database_restore_prepared = prepared;
            }
            CoreEvent::DatabaseMaintenanceStatusUpdated { status } => {
                self.database_maintenance = status;
            }
            CoreEvent::DatabaseCompactionFinished { result } => {
                self.database_maintenance.compaction_in_progress = false;
                self.last_database_compaction = Some(result);
            }
            CoreEvent::AttachmentBlobGcFinished { summary } => {
                self.database_maintenance.attachment_gc_in_progress = false;
                self.last_attachment_blob_gc = Some(summary);
            }
            CoreEvent::AttachmentBlobGcFailed { .. } => {
                self.database_maintenance.attachment_gc_in_progress = false;
            }
            CoreEvent::SyncStatusChanged { status } => {
                self.sync_status = status;
            }
            CoreEvent::ConversationsSynced { conversation_ids } => {
                // An inline edit that the user is typing survives the reload. The engine
                // follows only the newest selection, so a reload must not replace a chat
                // that was just clicked or is being created.
                let creating = self.pending_create_request_id.is_some();
                effect.reload_conversation = self
                    .pending_conversation_id
                    .or_else(|| self.active_tree.as_ref().map(|t| t.conversation().id))
                    .filter(|id| !creating && conversation_ids.contains(id));
            }
            CoreEvent::CostSummaryUpdated {
                period,
                summary,
                monthly_summary,
            } => {
                if let Some(monthly) = monthly_summary {
                    self.monthly_cost_summary = monthly.clone();
                    self.cost_summaries.insert(CostPeriod::ThisMonth, monthly);
                } else if period == CostPeriod::ThisMonth {
                    self.monthly_cost_summary = summary.clone();
                }
                self.cost_summaries.insert(period, summary.clone());
                if period == self.cost_period {
                    self.cost_summary = summary;
                }
            }
            CoreEvent::UsageByDayUpdated { period, usage } => {
                self.usage_charts.insert(period, Arc::new(usage.chart()));
                self.usage_failures.remove(&period);
                // An answer for another window can mean that this window's own was lost
                // with other skipped events, so it may ask again if its chart is missing.
                self.awaited_usage_period = None;
            }
            CoreEvent::UsageByDayFailed { period } => {
                self.usage_failures.insert(period);
                self.awaited_usage_period = None;
            }
            CoreEvent::ThemesImported { themes } => {
                for theme in themes {
                    // The preferences may have arrived before the active theme did, or the
                    // active theme was imported again. Built-in themes win on equal names.
                    if theme.name == self.active_theme_name && !is_builtin_theme_name(&theme.name) {
                        effect.imported_theme = Some(theme.clone());
                    }
                    if let Some(slot) = self.custom_themes.iter_mut().find(|t| t.name == theme.name)
                    {
                        *slot = theme;
                    } else {
                        self.custom_themes.push(theme);
                    }
                }
            }
            CoreEvent::SecretStoreStatusChanged { volatile, .. } => {
                if self.secret_store_volatile != volatile {
                    effect.sync_secret_store_placeholders = true;
                }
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
                    self.clear_over_context_confirm();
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
            // The view that sent the command handles the answer.
            CoreEvent::SaveDestinationChecked { .. }
            | CoreEvent::LibraryTransferUpdated { .. }
            | CoreEvent::ExportNeedsReplaceConfirmation { .. } => {}
            CoreEvent::MessageRequestLoaded {
                window_id,
                request_seq,
                conversation_id,
                message_id,
                snapshot,
            } => {
                if window_id == self.window_id
                    && request_seq == self.inspected_request_seq
                    && self.active_conversation_id() == Some(conversation_id)
                    && self.effective_inspected_message_id() == Some(message_id)
                {
                    let already_loaded = self
                        .inspected_request_state
                        .loaded_for(message_id)
                        .is_some();
                    let previous_id = self.inspected_request_state.message_id();
                    let (sanitized_snapshot, pretty_json) = match snapshot {
                        Some(mut snap) => {
                            snap.sanitize_and_bound();
                            let pretty = gpui_kit::SharedString::from(
                                serde_json::to_string_pretty(&*snap)
                                    .unwrap_or_else(|_| "{}".to_owned()),
                            );
                            (Some(std::sync::Arc::from(*snap)), Some(pretty))
                        }
                        None => (None, None),
                    };
                    let has_snapshot = sanitized_snapshot.is_some();
                    self.inspected_request_state = InspectedRequestState::Loaded {
                        message_id,
                        snapshot: sanitized_snapshot,
                        pretty_json,
                    };
                    if previous_id != Some(message_id) {
                        self.inspected_request_round = 0;
                    }
                    if self.mode == AppMode::Chat
                        && !self.inspector_collapsed
                        && self.inspector_tab == InspectorTab::Request
                        && !already_loaded
                    {
                        self.announce_inspector_request_outcome(has_snapshot);
                    }
                }
            }
            CoreEvent::Notification {
                level,
                title,
                message,
            } => {
                if let Some(key) = self.refresh_models_toast_key_for(&title) {
                    self.resolve_keyed_notification(&key, level, title, message);
                } else if level == NotificationLevel::Info && is_import_progress_title(&title) {
                    self.show_import_progress(title, message);
                } else {
                    // The result of an import takes the place of its progress toast.
                    if !is_import_result_title(&title)
                        || !self.resolve_keyed_notification(
                            IMPORT_PROGRESS_TOAST_KEY,
                            level,
                            title.as_str(),
                            message.as_str(),
                        )
                    {
                        self.push_notification(level, title, message);
                    }
                }
            }
            CoreEvent::WindowNotification {
                window_id,
                level,
                title,
                message,
            } => {
                if window_id != self.window_id {
                    return effect;
                }
                // No other window shows this toast, so none can announce it.
                self.toasts_announced_elsewhere = false;
                self.push_notification(level, title, message);
            }
            CoreEvent::OpenUrlActionRequested { .. }
            | CoreEvent::ImportFileProposed { .. }
            | CoreEvent::McpInstallProposed { .. }
            | CoreEvent::AttachmentBlobLoaded { .. } => {}
        }
        effect
    }

    /// Forgets what a missed deletion event would have removed. Returns whether Global Search
    /// must be repeated. The caller then asks the engine for the current state, which also
    /// announces deletions that are still waiting.
    pub(crate) fn forget_after_missed_events(&mut self) -> bool {
        self.deleting_messages.clear();
        self.unsaved_reply_ids.clear();
        self.search_hits.clear();
        self.search_has_more = false;
        self.search_next_offset = 0;
        self.search_loading_more = false;
        self.search_query_truncated = false;
        self.search_group_seq = self.search_group_seq.saturating_add(1);
        self.expanded_search_groups.clear();
        self.global_search_selected = 0;
        !self.search_query.trim().is_empty()
    }
}

fn upsert_tool_call(list: &mut Vec<ToolCallRecord>, updated: ToolCallRecord) {
    if let Some(existing) = list.iter_mut().find(|tc| tc.id == updated.id) {
        *existing = updated;
    } else {
        list.push(updated);
    }
}
