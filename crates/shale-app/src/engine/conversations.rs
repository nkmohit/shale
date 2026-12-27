use std::sync::Arc;

use shale_core::{
    Conversation, ConversationId, ConversationTree, CoreEvent, EndpointClass, Folder, FolderId,
    MessageId, MessageStatus, ModelBinding, ModelParams, NotificationLevel, PresetId,
};
use shale_store::repo::TitleOrigin;

use super::folder_setup::{folder_move_notice, model_after_move};
use super::knowledge::{cited_messages, spawn_citation_check};
use super::providers::complete_binding;
use super::titles::{FORK_TITLE_SUFFIX, automatic_title_sources, title_from_remaining_messages};
use super::*;

pub(super) async fn handle_select_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    selection: SelectionToken,
) {
    if !state.is_current_selection(selection) {
        return;
    }

    // Flush dirty buffered tokens from any active stream before reading SQLite so
    // switching away never risks losing up to 500 ms of streamed content.
    state.flush_dirty_active_streams().await;

    if !state.is_current_selection(selection) {
        return;
    }

    state.mark_conversation_shown(selection.window_id, conversation_id);
    let pre_load_terminal_seq = state.current_terminal_seq();
    if let Some(tree) = state.cached_tree_clone(conversation_id) {
        let cited = cited_messages(&tree);
        state.overlay_and_emit_selected_conversation(
            tree,
            conversation_id,
            selection,
            pre_load_terminal_seq,
        );
        spawn_citation_check(state, conversation_id, cited);
        return;
    }

    // The stream may finish while the tree is being read. The stamp then no longer matches,
    // so the snapshot is shown (overlaid with the terminal message) but not cached.
    let stamp = state.tree_cache_stamp(conversation_id);
    let task_state = Arc::clone(state);
    match tokio::task::spawn_blocking(move || task_state.load_tree_blocking(conversation_id)).await
    {
        Ok(Ok(tree)) => {
            state.cache_loaded_tree_if_fresh(tree.clone(), stamp);
            let cited = cited_messages(&tree);
            state.overlay_and_emit_selected_conversation(
                tree,
                conversation_id,
                selection,
                pre_load_terminal_seq,
            );
            spawn_citation_check(state, conversation_id, cited);
        }
        Ok(Err(shale_store::StoreError::NotFound { .. }))
            if state.is_conversation_deleted(conversation_id) =>
        {
            report_deleted_selection(state, conversation_id, selection);
        }
        Ok(Err(err)) => {
            if state.is_current_selection(selection) {
                state.emit(CoreEvent::ConversationLoadFailed {
                    window_id: selection.window_id,
                    conversation_id,
                });
                state.notify(
                    NotificationLevel::Error,
                    "Load Failed",
                    format!("Could not load conversation: {err}"),
                );
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "load_tree panicked");
            if state.is_current_selection(selection) {
                state.emit(CoreEvent::ConversationLoadFailed {
                    window_id: selection.window_id,
                    conversation_id,
                });
            }
        }
    }
}

/// Returns whether the conversation was created. The window is told either way.
pub(super) async fn handle_create_conversation(
    state: &Arc<EngineState>,
    window_id: Option<WindowId>,
    conv: Conversation,
    request_id: Option<u64>,
) -> bool {
    let epoch = state.tree_cache_epoch();
    let store = Arc::clone(&state.store);
    let conv_id = conv.id;
    match tokio::task::spawn_blocking(move || {
        let mut conv = conv;
        if let Some(folder_id) = conv.folder_id {
            let folders = store.list_folders()?;
            let chosen = conv.clone();
            // A folder that was deleted meanwhile leaves the chat unfiled.
            conv.join_folder(folders.iter().find(|folder| folder.id == folder_id));
            if chosen.preset_id.is_some() {
                conv.preset_id = chosen.preset_id;
                conv.model_binding = chosen.model_binding;
                conv.model_params = chosen.model_params;
            }
        }
        if let Some(model) = conv.model_binding.take() {
            conv.model_binding = Some(complete_binding(&store, model)?);
        }
        store.create_conversation(&conv)?;
        Ok::<_, shale_store::StoreError>(conv)
    })
    .await
    {
        Ok(Ok(conv)) => {
            let tree = ConversationTree::new(conv);
            state.mark_conversation_shown(window_id, conv_id);
            state.cache_tree_if_fresh(tree.clone(), epoch);
            state.emit(CoreEvent::ConversationCreated {
                request_id,
                tree: Box::new(tree),
            });
            state.emit_conversation_summary_updated(conv_id).await;
            true
        }
        Ok(Err(err)) => {
            state.emit(CoreEvent::ConversationCreateFailed {
                request_id,
                error: format!("Could not create conversation: {err}"),
            });
            false
        }
        Err(err) => {
            tracing::error!(error = %err, "create conversation panicked");
            state.emit(CoreEvent::ConversationCreateFailed {
                request_id,
                error: "Could not create conversation: worker task failed.".to_owned(),
            });
            false
        }
    }
}

/// Persists the preset, model, and parameters `conversation_id` continues with.
pub(super) async fn handle_set_conversation_selection(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    preset_id: Option<PresetId>,
    model: ModelBinding,
    params: ModelParams,
) {
    let not_saved = CoreEvent::ConversationSelectionNotSaved {
        conversation_id,
        preset_id,
        model: Box::new(model.clone()),
        params: Box::new(params.clone()),
    };
    // Before the save, because the window shows the choice even if the save fails.
    if params.local_only {
        state.keep_voice_on_local_network();
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let mut model = complete_binding(&store, model)?;
        // A window that has not yet heard of a local turn repeats the old address when the user
        // only changes a parameter. That is no choice of a hosted model.
        let stored = store.get_conversation(conversation_id)?.model_binding;
        if !model.chosen_by_user
            && stored.is_some_and(|stored| {
                stored.endpoint == Some(EndpointClass::Local)
                    && stored.provider_id == model.provider_id
            })
        {
            model.endpoint = Some(EndpointClass::Local);
        }
        store.set_conversation_selection(conversation_id, preset_id, &model, &params)?;
        store.get_conversation(conversation_id)
    })
    .await
    {
        Ok(Ok(conversation)) => {
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
        }
        Ok(Err(shale_store::StoreError::NotFound { .. }))
            if state.is_conversation_deleted(conversation_id) => {}
        Ok(Err(err)) => {
            state.emit(not_saved);
            state.notify(
                NotificationLevel::Error,
                "Model Selection Not Saved",
                format!("Could not save this chat's preset and model: {err}"),
            );
        }
        Err(err) => {
            state.emit(not_saved);
            tracing::error!(error = %err, "set_conversation_selection panicked");
        }
    }
}

pub(super) async fn handle_rename_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    title: String,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        match store.rename_conversation(conversation_id, &title) {
            Ok(()) => {}
            Err(shale_store::StoreError::NotFound { .. }) => {
                let mut conv = Conversation::new(title.clone());
                conv.id = conversation_id;
                store.create_conversation(&conv)?;
                // Records the title as typed by the user.
                store.rename_conversation(conversation_id, &title)?;
            }
            Err(err) => return Err(err),
        }
        store.get_conversation(conversation_id)
    })
    .await
    {
        Ok(Ok(conversation)) => {
            state.mark_manually_renamed(conversation_id);
            state.clear_conversation_deleted(conversation_id);
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Rename Failed",
                format!("Could not rename conversation: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "rename task panicked"),
    }
}

pub(super) async fn handle_delete_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
) {
    state
        .cancel_and_drain_conversation_stream(conversation_id, None, true, "conversation deleted")
        .await;
    state.invalidate_cached_tree(conversation_id);

    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let deleted = store.delete_conversation(conversation_id)?;
        let _ = store.shrink_memory();
        Ok::<_, shale_store::StoreError>(deleted)
    })
    .await
    {
        Ok(Ok(_deleted)) => {
            state.invalidate_cached_tree(conversation_id);
            // Deletions that waited for a compaction were dropped with the chat, so nothing
            // else would answer them.
            if let Ok(mut pending) = state.pending_message_deletions.lock() {
                pending.retain(|&(id, _)| id != conversation_id);
            }
            state.forget_unsaved_replies(conversation_id).await;
            state.forget_drafts(conversation_id);
            state.forget_citation_checks(conversation_id);
            state.emit(CoreEvent::ConversationDeleted { conversation_id });
            state.dispatch_rating_summary();
        }
        Ok(Err(err)) => {
            state.clear_conversation_deleted(conversation_id);
            state.notify(
                NotificationLevel::Error,
                "Delete Failed",
                format!("Could not delete conversation: {err}"),
            );
        }
        Err(err) => {
            state.clear_conversation_deleted(conversation_id);
            tracing::error!(error = %err, "delete task panicked");
        }
    }
}

pub(super) async fn handle_count_conversation_branches(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.count_conversation_branches(conversation_id))
        .await
    {
        Ok(Ok(branch_count)) => state.emit(CoreEvent::ConversationBranchesCounted {
            conversation_id,
            branch_count,
        }),
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Warning,
                "Branch Count Failed",
                format!("Could not count the branches of this conversation: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "count conversation branches panicked"),
    }
}

pub(super) async fn handle_pin_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    pinned: bool,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        match store.set_conversation_pinned(conversation_id, pinned) {
            Ok(()) => {}
            Err(shale_store::StoreError::NotFound { .. }) => {
                let mut conv = Conversation::new("New Chat");
                conv.id = conversation_id;
                conv.pinned = pinned;
                store.create_conversation(&conv)?;
            }
            Err(err) => return Err(err),
        }
        store.get_conversation(conversation_id)
    })
    .await
    {
        Ok(Ok(conversation)) => {
            state.clear_conversation_deleted(conversation_id);
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Pin Failed",
                format!("Could not update pin state: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "pin task panicked"),
    }
}

pub(super) async fn handle_switch_branch(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    delta: isize,
) {
    activate_branch(
        state,
        conversation_id,
        "Branch Switch Failed",
        move |tree| tree.switch_sibling(message_id, delta),
    )
    .await;
}

pub(super) async fn handle_select_branch_node(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
) {
    activate_branch(
        state,
        conversation_id,
        "Branch Selection Failed",
        move |tree| tree.switch_to_branch(message_id),
    )
    .await;
}

/// Moves the viewed branch of a conversation to the leaf chosen by `select_leaf`.
///
/// Navigation only changes `active_leaf`, so a reply streaming on any branch keeps running
/// and keeps persisting to its own message, and its pending tool approvals stay open. Tree
/// structure cannot change underneath this function because every command that inserts
/// messages runs on the same per-conversation lane. The live stream only rewrites the
/// contents of its own message, which the two paths below account for:
///
/// - Cached tree: the entry stays in the cache, so checkpoints keep landing in it, and only
///   its `active_leaf` is updated once SQLite has accepted the change.
/// - Cache miss: the stream's persist lock is held from the SQLite read until the loaded tree
///   is cached, so no checkpoint can fall between the two and be missing from the cache.
async fn activate_branch<F>(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    failure_title: &'static str,
    select_leaf: F,
) where
    F: FnOnce(&mut ConversationTree) -> shale_core::CoreResult<MessageId> + Send + 'static,
{
    let cached = state.cached_tree_clone(conversation_id);
    let loads_from_store = cached.is_none();
    let _persist_guard = match state.active_stream_persist_lock(conversation_id) {
        Some(persist_lock) if loads_from_store => Some(persist_lock.lock_owned().await),
        _ => None,
    };
    // Captured only once the persist lock is held: a checkpoint that finishes during the wait
    // changes the stamp, although the SQLite read below already includes it.
    let stamp = state.tree_cache_stamp(conversation_id);

    let store = Arc::clone(&state.store);
    let task_state = Arc::clone(state);
    match tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => task_state.load_tree_blocking(conversation_id)?,
        };
        let leaf = select_leaf(&mut tree)?;
        store.set_active_leaf(conversation_id, Some(leaf))?;
        Ok::<_, shale_store::StoreError>((tree, leaf))
    })
    .await
    {
        Ok(Ok((tree, leaf))) => {
            if loads_from_store {
                state.cache_loaded_tree_if_fresh(tree.clone(), stamp);
            } else {
                state.set_cached_active_branch(conversation_id, leaf);
            }
            state.overlay_and_emit_activated_branch(conversation_id, tree);
        }
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Warning, failure_title, format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "activate_branch panicked"),
    }
}

/// Answers a window that asked for a chat after it was deleted, or that missed the delete event.
///
/// Reporting the delete again ends the wait and closes the chat where it is still open.
fn report_deleted_selection(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    selection: SelectionToken,
) {
    state.emit(CoreEvent::ConversationDeleted { conversation_id });
    if state.is_current_selection(selection) {
        state.notify(
            NotificationLevel::Warning,
            "Chat Deleted",
            "This chat was deleted, so it cannot be opened.",
        );
    }
}

/// Shows `message_id`, activating the branch that contains it if it is not on the active path.
///
/// A live stream keeps running, and the tree cache is kept in step with it in the same way as
/// in [`activate_branch`]. Unlike a branch switch, this gives way to a newer selection.
pub(super) async fn handle_reveal_message(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    selection: SelectionToken,
) {
    if !state.is_current_selection(selection) {
        return;
    }
    // Takes the persist lock itself, so it must run before that lock is held below.
    state.flush_dirty_active_streams().await;
    if !state.is_current_selection(selection) {
        return;
    }

    let pre_load_terminal_seq = state.current_terminal_seq();
    let cached = state.cached_tree_clone(conversation_id);
    let loads_from_store = cached.is_none();
    let _persist_guard = match state.active_stream_persist_lock(conversation_id) {
        Some(persist_lock) if loads_from_store => Some(persist_lock.lock_owned().await),
        _ => None,
    };
    // Captured under the persist lock, for the reason given in `activate_branch`.
    let stamp = state.tree_cache_stamp(conversation_id);

    let task_state = Arc::clone(state);
    match tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => task_state.load_tree_blocking(conversation_id)?,
        };
        let on_active_path = tree
            .current_active_path()
            .iter()
            .any(|msg| msg.id == message_id);
        let new_leaf = if on_active_path {
            None
        } else {
            let leaf = tree.switch_to_branch(message_id)?;
            task_state
                .store
                .set_active_leaf(conversation_id, Some(leaf))?;
            Some(leaf)
        };
        Ok::<_, shale_store::StoreError>((tree, new_leaf))
    })
    .await
    {
        Ok(Ok((tree, new_leaf))) => {
            if loads_from_store {
                state.cache_loaded_tree_if_fresh(tree.clone(), stamp);
            } else if let Some(leaf) = new_leaf {
                state.set_cached_active_branch(conversation_id, leaf);
            }
            if new_leaf.is_some() {
                state.emit(CoreEvent::ConversationUpdated {
                    conversation: tree.conversation().clone(),
                });
            }
            state.overlay_and_emit_selected_conversation(
                tree,
                conversation_id,
                selection,
                pre_load_terminal_seq,
            );
        }
        Ok(Err(shale_store::StoreError::NotFound { .. }))
            if state.is_conversation_deleted(conversation_id) =>
        {
            report_deleted_selection(state, conversation_id, selection);
        }
        Ok(Err(err)) => {
            if state.is_current_selection(selection) {
                state.emit(CoreEvent::ConversationLoadFailed {
                    window_id: selection.window_id,
                    conversation_id,
                });
            }
            state.notify(
                NotificationLevel::Warning,
                "Could Not Show Message",
                format!("{err}"),
            );
        }
        Err(err) => {
            tracing::error!(error = %err, "reveal_message panicked");
            if state.is_current_selection(selection) {
                state.emit(CoreEvent::ConversationLoadFailed {
                    window_id: selection.window_id,
                    conversation_id,
                });
            }
        }
    }
}

/// Re-reads a conversation header after a storage change and hands it to the cache and the UI.
pub(super) async fn emit_stored_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.get_conversation(conversation_id)).await {
        Ok(Ok(conversation)) => {
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
        }
        Ok(Err(err)) => tracing::error!(error = %err, "could not reload conversation"),
        Err(err) => tracing::error!(error = %err, "reload conversation task panicked"),
    }
}

impl EngineState {
    /// Tells every window that a deletion is waiting, so that none of them sends a command that
    /// names a message which may be about to go.
    pub(super) fn announce_message_deletion(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) {
        if let Ok(mut pending) = self.pending_message_deletions.lock() {
            pending.insert((conversation_id, message_id));
            self.emit(CoreEvent::MessageDeletePending {
                conversation_id,
                message_id,
            });
        }
    }

    /// Emits the outcome of a deletion and stops announcing it.
    fn answer_message_deletion(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        answer: CoreEvent,
    ) {
        let mut pending = self.pending_message_deletions.lock();
        if let Ok(pending) = &mut pending {
            pending.remove(&(conversation_id, message_id));
        }
        self.emit(answer);
    }

    /// Repeats the unanswered deletions for a window that has just opened or missed events.
    pub(super) fn resend_pending_message_deletions(&self) {
        if let Ok(pending) = self.pending_message_deletions.lock() {
            for &(conversation_id, message_id) in pending.iter() {
                self.emit(CoreEvent::MessageDeletePending {
                    conversation_id,
                    message_id,
                });
            }
        }
    }
}

pub(super) async fn handle_delete_message(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
) {
    // Streams only start on this conversation's command lane, so none can begin while this
    // runs. One may still be writing to another branch, though, so work on a clone here and
    // prune the shared cached tree in place below: taking it out of the cache would lose the
    // updates that stream makes in the meantime.
    let streaming_id = state.active_stream_message_id(conversation_id);
    let cached = state.cached_tree_clone(conversation_id);
    let auto_title_mode = state.current_preferences().auto_title_mode;
    let task_state = Arc::clone(state);
    let deleted = match tokio::task::spawn_blocking(move || {
        let store = &task_state.store;
        let mut tree = match cached {
            Some(tree) => tree,
            None => task_state.load_tree_blocking(conversation_id)?,
        };
        let title_sources =
            automatic_title_sources(&tree, store.conversation_title_origin(conversation_id)?);
        let parent_id = tree.get(message_id).and_then(|message| message.parent_id);
        let removed = tree.remove_subtree(message_id)?;
        if streaming_id.is_some_and(|id| removed.contains(&id)) {
            return Ok(None);
        }
        let active_leaf = tree.conversation().active_leaf;
        // An automatic title repeats the text of the message it came from, so it has to go too.
        let replacement_title = title_sources
            .iter()
            .any(|id| removed.contains(id))
            .then(|| title_from_remaining_messages(&tree, auto_title_mode));
        store.delete_message_subtree(
            message_id,
            active_leaf,
            tree.branch_choices()
                .find(|&(parent, _)| Some(parent) == parent_id),
            replacement_title
                .as_ref()
                .map(|(title, source)| (title.as_str(), *source)),
        )?;
        let retitled = replacement_title.map(|(title, _)| title);
        Ok::<_, shale_store::StoreError>(Some((active_leaf, retitled, removed)))
    })
    .await
    {
        Ok(Ok(Some((active_leaf, retitled, removed)))) => {
            state.forget_unsaved_messages(&removed).await;
            if let Ok(mut deleted) = state.deleted_messages.lock() {
                deleted.extend(removed);
            }
            state.remove_cached_subtree(conversation_id, message_id);
            state.answer_message_deletion(
                conversation_id,
                message_id,
                CoreEvent::MessageDeleted {
                    conversation_id,
                    message_id,
                    active_leaf,
                },
            );
            if retitled.is_some() {
                emit_stored_conversation(state, conversation_id).await;
            }
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
            // The ratings of the removed replies are gone too.
            state.dispatch_rating_summary();
            true
        }
        Ok(Ok(None)) => {
            state.notify(
                NotificationLevel::Warning,
                "Response Still Streaming",
                "Stop the response before deleting this message.",
            );
            false
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Delete Failed",
                format!("Could not delete message: {err}"),
            );
            false
        }
        Err(err) => {
            tracing::error!(error = %err, "delete message task panicked");
            false
        }
    };
    if !deleted {
        // The UI holds back edits in this conversation until it hears the outcome.
        state.answer_message_deletion(
            conversation_id,
            message_id,
            CoreEvent::MessageDeleteFailed {
                conversation_id,
                message_id,
            },
        );
    }
}

/// Returns the message in `forked` that stands for `source`, the title source in `tree`: the
/// copy of the deepest message that the path to `source` and the forked path share.
fn copied_title_source(
    tree: &ConversationTree,
    forked: &ConversationTree,
    source: MessageId,
    pivot: MessageId,
) -> Option<MessageId> {
    let shared = tree
        .active_path(source)
        .iter()
        .zip(tree.active_path(pivot))
        .take_while(|(a, b)| a.id == b.id)
        .count();
    let copies = forked.active_path(forked.conversation().active_leaf?);
    Some(copies.get(shared.checked_sub(1)?)?.id)
}

pub(super) async fn handle_fork_conversation(
    state: &Arc<EngineState>,
    window_id: Option<WindowId>,
    conversation_id: ConversationId,
    pivot_message_id: MessageId,
    new_title: Option<String>,
) {
    state.flush_dirty_active_streams().await;
    let epoch = state.tree_cache_epoch();
    let source_stamp = state.tree_cache_stamp(conversation_id);
    let cached = state.cached_tree_clone(conversation_id);
    let task_state = Arc::clone(state);
    match tokio::task::spawn_blocking(move || {
        let (mut tree, loaded_from_store) = match cached {
            Some(tree) => (tree, false),
            None => (task_state.load_tree_blocking(conversation_id)?, true),
        };
        let source_for_cache = loaded_from_store.then(|| tree.clone());
        task_state.overlay_live_stream_onto_tree(conversation_id, &mut tree);
        let title_origin = match new_title {
            Some(_) => TitleOrigin::User,
            None => task_state
                .store
                .conversation_title_origin(conversation_id)?,
        };
        let title = new_title
            .unwrap_or_else(|| format!("{}{FORK_TITLE_SUFFIX}", tree.conversation().title));
        let mut forked = tree.fork_from(pivot_message_id, title)?;
        let in_progress_ids: Vec<MessageId> = forked
            .all_messages()
            .filter(|m| m.status.is_in_progress())
            .map(|m| m.id)
            .collect();
        for mid in in_progress_ids {
            if let Some(msg) = forked.get_mut(mid) {
                msg.status = MessageStatus::Cancelled;
            }
        }
        task_state.store.save_fork(&forked, conversation_id)?;
        let forked_conversation = forked.conversation();
        match title_origin {
            TitleOrigin::Unknown => {}
            TitleOrigin::User => {
                task_state
                    .store
                    .rename_conversation(forked_conversation.id, &forked_conversation.title)?;
            }
            TitleOrigin::Message(source) => {
                if let Some(copy) = copied_title_source(&tree, &forked, source, pivot_message_id) {
                    task_state.store.set_automatic_title(
                        forked_conversation.id,
                        &forked_conversation.title,
                        copy,
                    )?;
                }
            }
        }
        Ok::<_, shale_store::StoreError>((source_for_cache, forked))
    })
    .await
    {
        Ok(Ok((source_for_cache, forked))) => {
            let forked_id = forked.conversation().id;
            let cited = cited_messages(&forked);
            if let Some(source) = source_for_cache {
                state.cache_loaded_tree_if_fresh(source, source_stamp);
            }
            state.mark_conversation_shown(window_id, forked_id);
            state.cache_tree_if_fresh(forked.clone(), epoch);
            state.copy_unsaved_knowledge_exclusions(conversation_id, forked_id);
            state.emit_knowledge_overrides_updated().await;
            state.emit(CoreEvent::ConversationLoaded {
                tree: Box::new(forked),
            });
            spawn_citation_check(state, forked_id, cited);
            state.emit_conversation_summary_updated(forked_id).await;
        }
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Fork Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "fork task panicked"),
    }
}

pub(super) async fn handle_create_folder(state: &Arc<EngineState>, name: String) {
    let trimmed = name.trim().to_owned();
    if trimmed.is_empty() {
        state.notify(
            NotificationLevel::Warning,
            "Invalid Folder Name",
            "Folder name cannot be empty.",
        );
        return;
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let existing = store.list_folders()?;
        let next_order = existing
            .iter()
            .map(|f| f.sort_order)
            .max()
            .map_or(0, |m| m.saturating_add(1));
        store.create_folder(&Folder::new(trimmed, next_order))
    })
    .await
    {
        Ok(Ok(())) => {
            state.emit_conversations_loaded().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Folder Create Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "create_folder panicked"),
    }
}

pub(super) async fn handle_rename_folder(
    state: &Arc<EngineState>,
    folder_id: FolderId,
    name: String,
) {
    let trimmed = name.trim().to_owned();
    if trimmed.is_empty() {
        state.notify(
            NotificationLevel::Warning,
            "Invalid Folder Name",
            "Folder name cannot be empty.",
        );
        return;
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.rename_folder(folder_id, &trimmed)).await {
        Ok(Ok(())) => {
            state.emit_conversations_loaded().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Folder Rename Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "rename_folder panicked"),
    }
}

pub(super) async fn handle_delete_folder(state: &Arc<EngineState>, folder_id: FolderId) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.delete_folder(folder_id)).await {
        Ok(Ok(_)) => {
            state.clear_cached_folder(folder_id);
            state.emit_conversations_loaded().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Folder Delete Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "delete_folder panicked"),
    }
}

pub(super) async fn handle_move_conversation_to_folder(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    folder_id: Option<FolderId>,
) {
    let store = Arc::clone(&state.store);
    let preferences = state.current_preferences();
    match tokio::task::spawn_blocking(move || {
        let before = store.get_conversation(conversation_id)?;
        store.move_conversation_to_folder(conversation_id, folder_id)?;
        let after = store.get_conversation(conversation_id)?;
        let model = model_after_move(&store, &after, &preferences);
        let notice = folder_move_notice(&before, &after, model);
        Ok::<_, shale_store::StoreError>((after, notice))
    })
    .await
    {
        Ok(Ok((conversation, notice))) => {
            if let Some(notice) = notice {
                state.notify(NotificationLevel::Info, "Chat Instructions Changed", notice);
            }
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Move Conversation Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "move_conversation_to_folder panicked"),
    }
}

pub(super) async fn handle_reorder_folders(state: &Arc<EngineState>, ordered_ids: Vec<FolderId>) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.reorder_folders(&ordered_ids)).await {
        Ok(Ok(())) => {
            state.emit_conversations_loaded().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Folder Reorder Failed",
                format!("{err}"),
            );
            state.emit_conversations_loaded().await;
        }
        Err(err) => tracing::error!(error = %err, "reorder_folders panicked"),
    }
}

pub(super) async fn handle_move_folder(
    state: &Arc<EngineState>,
    folder_id: FolderId,
    parent_id: Option<FolderId>,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.move_folder(folder_id, parent_id)).await {
        Ok(Ok(())) => {
            state.emit_conversations_loaded().await;
        }
        Ok(Err(shale_store::StoreError::InvalidInput(msg))) => {
            state.notify(NotificationLevel::Warning, "Cannot Move Folder", msg);
            state.emit_conversations_loaded().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Folder Move Failed",
                format!("{err}"),
            );
            state.emit_conversations_loaded().await;
        }
        Err(err) => tracing::error!(error = %err, "move_folder panicked"),
    }
}

pub(super) async fn handle_archive_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    archived: bool,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.set_conversation_archived(conversation_id, archived)?;
        store.get_conversation(conversation_id)
    })
    .await
    {
        Ok(Ok(conversation)) => {
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Archive Failed",
                format!("Could not update archive state: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "archive task panicked"),
    }
}

pub(super) async fn handle_add_conversation_tag(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    tag: String,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let _ = store.add_conversation_tag(conversation_id, &tag)?;
        store.get_conversation(conversation_id)
    })
    .await
    {
        Ok(Ok(conversation)) => {
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
        }
        Ok(Err(shale_store::StoreError::InvalidInput(msg))) => {
            state.notify(NotificationLevel::Warning, "Cannot Add Tag", msg);
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Tag Update Failed",
                format!("Could not add tag: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "add_conversation_tag panicked"),
    }
}

pub(super) async fn handle_remove_conversation_tag(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    tag: String,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let _ = store.remove_conversation_tag(conversation_id, &tag)?;
        store.get_conversation(conversation_id)
    })
    .await
    {
        Ok(Ok(conversation)) => {
            state.update_cached_conversation(&conversation);
            state.emit(CoreEvent::ConversationUpdated { conversation });
            state
                .emit_conversation_summary_updated(conversation_id)
                .await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Tag Update Failed",
                format!("Could not remove tag: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "remove_conversation_tag panicked"),
    }
}

pub(super) async fn handle_bulk_move_conversations_to_folder(
    state: &Arc<EngineState>,
    conversation_ids: Vec<ConversationId>,
    folder_id: Option<FolderId>,
) {
    let cached_ids = state.cached_conversation_ids_in(&conversation_ids);
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.bulk_move_conversations_to_folder(&conversation_ids, folder_id)?;
        let updated = cached_ids
            .into_iter()
            .filter_map(|id| store.get_conversation(id).ok())
            .collect::<Vec<_>>();
        Ok::<_, shale_store::StoreError>(updated)
    })
    .await
    {
        Ok(Ok(updated)) => {
            for conv in updated {
                state.update_cached_conversation(&conv);
                state.emit(CoreEvent::ConversationUpdated { conversation: conv });
            }
            state.emit_conversations_loaded().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Bulk move failed",
                format!("{err}"),
            );
            state.emit_conversations_loaded().await;
        }
        Err(err) => tracing::error!(error = %err, "bulk_move_conversations_to_folder panicked"),
    }
}

pub(super) async fn handle_bulk_pin_conversations(
    state: &Arc<EngineState>,
    conversation_ids: Vec<ConversationId>,
    pinned: bool,
) {
    let cached_ids = state.cached_conversation_ids_in(&conversation_ids);
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.bulk_set_conversations_pinned(&conversation_ids, pinned)?;
        let updated = cached_ids
            .into_iter()
            .filter_map(|id| store.get_conversation(id).ok())
            .collect::<Vec<_>>();
        Ok::<_, shale_store::StoreError>(updated)
    })
    .await
    {
        Ok(Ok(updated)) => {
            for conv in updated {
                state.update_cached_conversation(&conv);
                state.emit(CoreEvent::ConversationUpdated { conversation: conv });
            }
            state.emit_conversations_loaded().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Bulk pin failed",
                format!("{err}"),
            );
            state.emit_conversations_loaded().await;
        }
        Err(err) => tracing::error!(error = %err, "bulk_pin_conversations panicked"),
    }
}

pub(super) async fn handle_bulk_archive_conversations(
    state: &Arc<EngineState>,
    conversation_ids: Vec<ConversationId>,
    archived: bool,
) {
    let cached_ids = state.cached_conversation_ids_in(&conversation_ids);
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.bulk_set_conversations_archived(&conversation_ids, archived)?;
        let updated = cached_ids
            .into_iter()
            .filter_map(|id| store.get_conversation(id).ok())
            .collect::<Vec<_>>();
        Ok::<_, shale_store::StoreError>(updated)
    })
    .await
    {
        Ok(Ok(updated)) => {
            for conv in updated {
                state.update_cached_conversation(&conv);
                state.emit(CoreEvent::ConversationUpdated { conversation: conv });
            }
            state.emit_conversations_loaded().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Bulk archive failed",
                format!("{err}"),
            );
            state.emit_conversations_loaded().await;
        }
        Err(err) => tracing::error!(error = %err, "bulk_archive_conversations panicked"),
    }
}

pub(super) async fn handle_bulk_delete_conversations(
    state: &Arc<EngineState>,
    conversation_ids: Vec<ConversationId>,
) {
    for &id in &conversation_ids {
        state
            .cancel_and_drain_conversation_stream(id, None, true, "conversation deleted")
            .await;
        state.invalidate_cached_tree(id);
    }
    let ids_for_store = conversation_ids.clone();
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let deleted = store.bulk_delete_conversations(&ids_for_store)?;
        let _ = store.shrink_memory();
        Ok::<_, shale_store::StoreError>(deleted)
    })
    .await
    {
        Ok(Ok(deleted)) => {
            for id in &deleted {
                state.invalidate_cached_tree(*id);
                if let Ok(mut pending) = state.pending_message_deletions.lock() {
                    pending.retain(|&(pending_id, _)| pending_id != *id);
                }
                state.forget_unsaved_replies(*id).await;
                state.forget_drafts(*id);
                state.emit(CoreEvent::ConversationDeleted {
                    conversation_id: *id,
                });
            }
            state.dispatch_rating_summary();
            state.emit_conversations_loaded().await;
            if !deleted.is_empty() {
                state.notify(
                    NotificationLevel::Info,
                    "Conversations Deleted",
                    format!(
                        "Deleted {} conversation{}.",
                        deleted.len(),
                        if deleted.len() == 1 { "" } else { "s" }
                    ),
                );
            }
        }
        Ok(Err(err)) => {
            for id in conversation_ids {
                state.clear_conversation_deleted(id);
            }
            state.notify(
                NotificationLevel::Error,
                "Bulk Delete Failed",
                format!("{err}"),
            );
            state.emit_conversations_loaded().await;
        }
        Err(err) => {
            for id in conversation_ids {
                state.clear_conversation_deleted(id);
            }
            tracing::error!(error = %err, "bulk_delete_conversations panicked");
        }
    }
}

impl EngineState {
    pub(super) async fn emit_conversations_loaded(self: &Arc<Self>) -> Vec<ConversationId> {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || {
            let conversations = store.list_conversations()?;
            let folders = store.list_folders()?;
            Ok::<_, shale_store::StoreError>((conversations, folders))
        })
        .await
        {
            Ok(Ok((conversations, folders))) => {
                let ids = conversations.iter().map(|c| c.id).collect();
                self.emit(CoreEvent::ConversationsLoaded {
                    conversations,
                    folders,
                });
                ids
            }
            Ok(Err(err)) => {
                self.notify(
                    NotificationLevel::Error,
                    "Storage Error",
                    format!("Failed to load conversations: {err}"),
                );
                Vec::new()
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while loading conversations");
                Vec::new()
            }
        }
    }

    /// Queries a single conversation's denormalized sidebar summary by primary
    /// key and emits [`CoreEvent::ConversationSummaryUpdated`], avoiding a full
    /// sidebar table scan and full list resend.
    pub(super) async fn emit_conversation_summary_updated(
        self: &Arc<Self>,
        conversation_id: ConversationId,
    ) {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || store.get_conversation_summary(conversation_id))
            .await
        {
            Ok(Ok(summary)) => {
                if !self.is_conversation_deleted(conversation_id) {
                    self.emit(CoreEvent::ConversationSummaryUpdated { summary });
                }
            }
            Ok(Err(shale_store::StoreError::NotFound { .. }))
                if self.is_conversation_deleted(conversation_id) => {}
            Ok(Err(err)) => {
                tracing::warn!(
                    error = %err,
                    conversation_id = %conversation_id,
                    "failed to load conversation summary"
                );
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    conversation_id = %conversation_id,
                    "blocking task panicked while loading conversation summary"
                );
            }
        }
    }
}
