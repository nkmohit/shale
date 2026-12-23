use std::collections::HashMap;
use std::sync::Arc;

use shale_core::{
    Conversation, ConversationId, ConversationTree, CoreEvent, FolderId, Message, MessageId,
    MessageStatus, PresetId, ToolCallRecord,
};
use shale_store::Store;

use super::*;

pub(super) struct CachedTreeEntry {
    tree: ConversationTree,
    last_used: u64,
}

/// Bounded LRU cache of open/recent [`ConversationTree`] instances owned by [`EngineState`].
///
/// Mutations on a conversation apply incrementally to both the cached tree and SQLite,
/// avoiding O(N) full-tree SQLite reads and JSON deserialization on send, branch switch,
/// edit-and-branch, regenerate, fork, export, and re-selection.
///
/// `global_epoch` is incremented on cross-lane global mutations (folder/preset deletion,
/// bulk imports) so an in-flight conversation task cannot re-insert a stale snapshot.
pub(super) struct TreeCache {
    entries: HashMap<ConversationId, CachedTreeEntry>,
    next_seq: u64,
    global_epoch: u64,
    capacity: usize,
}

impl TreeCache {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::with_capacity(capacity),
            next_seq: 0,
            global_epoch: 0,
            capacity: capacity.max(1),
        }
    }

    fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.next_seq
    }

    fn epoch(&self) -> u64 {
        self.global_epoch
    }

    fn get_cloned(&mut self, id: ConversationId) -> Option<ConversationTree> {
        let seq = self.bump_seq();
        let entry = self.entries.get_mut(&id)?;
        entry.last_used = seq;
        Some(entry.tree.clone())
    }

    fn take(&mut self, id: ConversationId) -> (Option<ConversationTree>, u64) {
        let epoch = self.global_epoch;
        let tree = self.entries.remove(&id).map(|e| e.tree);
        (tree, epoch)
    }

    fn insert(&mut self, tree: ConversationTree) {
        let id = tree.conversation().id;
        let seq = self.bump_seq();
        self.entries.insert(
            id,
            CachedTreeEntry {
                tree,
                last_used: seq,
            },
        );
        while self.entries.len() > self.capacity {
            let Some(oldest_id) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(&cid, _)| cid)
            else {
                break;
            };
            self.entries.remove(&oldest_id);
        }
    }

    fn insert_if_fresh(&mut self, tree: ConversationTree, expected_epoch: u64) {
        if self.global_epoch == expected_epoch {
            self.insert(tree);
        }
    }

    fn remove(&mut self, id: ConversationId) {
        self.entries.remove(&id);
    }

    fn clear(&mut self) {
        self.global_epoch = self.global_epoch.saturating_add(1);
        self.entries.clear();
    }

    fn update_conversation(&mut self, conv: &Conversation) {
        if let Some(entry) = self.entries.get_mut(&conv.id) {
            *entry.tree.conversation_mut() = conv.clone();
        }
    }

    fn update_message(&mut self, conversation_id: ConversationId, msg: &Message) {
        if let Some(entry) = self.entries.get_mut(&conversation_id)
            && let Some(slot) = entry.tree.get_mut(msg.id)
        {
            *slot = msg.clone();
        }
    }

    fn append_message_content(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        content_delta: &str,
        reasoning_delta: Option<&str>,
    ) {
        if let Some(entry) = self.entries.get_mut(&conversation_id)
            && let Some(slot) = entry.tree.get_mut(message_id)
        {
            if !content_delta.is_empty() {
                slot.content.push_str(content_delta);
            }
            if let Some(delta) = reasoning_delta
                && !delta.is_empty()
            {
                slot.reasoning
                    .get_or_insert_with(String::new)
                    .push_str(delta);
            }
        }
    }

    fn insert_branches(
        &mut self,
        conversation_id: ConversationId,
        messages: &[Message],
        activate: Option<MessageId>,
    ) {
        let Some(entry) = self.entries.get_mut(&conversation_id) else {
            return;
        };
        if let Err(err) = entry.tree.insert_branches(messages.to_vec(), activate) {
            // The stored tree is complete, so reloading it repairs the cache.
            tracing::warn!(error = %err, "dropping cached tree after a failed branch insert");
            self.entries.remove(&conversation_id);
        }
    }

    fn update_message_tool_calls(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_calls: &[ToolCallRecord],
    ) {
        if let Some(entry) = self.entries.get_mut(&conversation_id)
            && let Some(slot) = entry.tree.get_mut(message_id)
        {
            slot.tool_calls = tool_calls.to_vec();
        }
    }

    fn clear_folder(&mut self, folder_id: FolderId) {
        self.global_epoch = self.global_epoch.saturating_add(1);
        for entry in self.entries.values_mut() {
            if entry.tree.conversation().folder_id == Some(folder_id) {
                entry.tree.conversation_mut().folder_id = None;
            }
        }
    }

    fn clear_preset(&mut self, preset_id: PresetId) {
        self.global_epoch = self.global_epoch.saturating_add(1);
        for entry in self.entries.values_mut() {
            if entry.tree.conversation().preset_id == Some(preset_id) {
                entry.tree.conversation_mut().preset_id = None;
            }
        }
    }
}

pub(super) fn reconcile_tree_in_progress_messages(
    store: &Store,
    tree: &mut ConversationTree,
) -> shale_store::StoreResult<()> {
    let stale_ids: Vec<MessageId> = tree
        .all_messages()
        .filter(|m| m.status.is_in_progress())
        .map(|m| m.id)
        .collect();
    for mid in stale_ids {
        store.update_message_status(mid, &MessageStatus::Cancelled)?;
        if let Some(msg) = tree.get_mut(mid) {
            msg.status = MessageStatus::Cancelled;
        }
    }
    Ok(())
}

pub(super) async fn reconcile_orphaned_streaming_messages(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: Option<MessageId>,
) {
    // If a live stream is currently registered for this conversation, let it finish cleanly.
    if state.cancel_conversation_stream(conversation_id, message_id) {
        return;
    }

    let (cached, epoch) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let mut updated = Vec::new();
        let mut tree = match cached {
            Some(tree) => tree,
            None => match store.load_tree(conversation_id) {
                Ok(tree) => tree,
                Err(shale_store::StoreError::NotFound { .. }) => return Ok((None, updated)),
                Err(err) => return Err(err),
            },
        };
        let matching_ids: Vec<MessageId> = tree
            .all_messages()
            .filter(|msg| {
                let matches_target = message_id.is_none_or(|target| target == msg.id);
                matches_target && msg.status.is_in_progress()
            })
            .map(|msg| msg.id)
            .collect();
        for mid in matching_ids {
            store.update_message_status(mid, &MessageStatus::Cancelled)?;
            if let Some(msg) = tree.get_mut(mid) {
                msg.status = MessageStatus::Cancelled;
                updated.push((msg.id, msg.usage, msg.latency));
            }
        }
        Ok::<_, shale_store::StoreError>((Some(tree), updated))
    })
    .await
    {
        Ok(Ok((maybe_tree, reconciled))) => {
            if let Some(tree) = maybe_tree {
                state.cache_tree_if_fresh(tree, epoch);
            }
            for (mid, usage, latency) in reconciled {
                state.emit(CoreEvent::StreamFinished {
                    conversation_id,
                    message_id: mid,
                    usage,
                    latency,
                    status: MessageStatus::Cancelled,
                });
            }
        }
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to reconcile interrupted messages", err);
        }
        Err(err) => {
            state.report_persistence_error("Interrupted message reconciliation task failed", err);
        }
    }
}

impl EngineState {
    pub(super) fn tree_cache_epoch(&self) -> u64 {
        self.tree_cache.lock().map_or(0, |cache| cache.epoch())
    }

    pub(super) fn cached_tree_clone(
        &self,
        conversation_id: ConversationId,
    ) -> Option<ConversationTree> {
        self.tree_cache
            .lock()
            .ok()
            .and_then(|mut cache| cache.get_cloned(conversation_id))
    }

    pub(super) fn take_cached_tree(
        &self,
        conversation_id: ConversationId,
    ) -> (Option<ConversationTree>, u64) {
        self.tree_cache
            .lock()
            .map_or((None, 0), |mut cache| cache.take(conversation_id))
    }

    pub(super) fn cache_tree(&self, tree: ConversationTree) {
        let cid = tree.conversation().id;
        if self.is_conversation_deleted(cid) {
            return;
        }
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.insert(tree);
        }
    }

    pub(super) fn cache_tree_if_fresh(&self, tree: ConversationTree, expected_epoch: u64) {
        let cid = tree.conversation().id;
        if self.is_conversation_deleted(cid) {
            return;
        }
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.insert_if_fresh(tree, expected_epoch);
        }
    }

    pub(super) fn invalidate_cached_tree(&self, conversation_id: ConversationId) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.remove(conversation_id);
        }
    }

    pub(super) fn clear_tree_cache(&self) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.clear();
        }
    }

    pub(super) fn update_cached_conversation(&self, conversation: &Conversation) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.update_conversation(conversation);
        }
    }

    pub(super) fn update_cached_message(&self, conversation_id: ConversationId, message: &Message) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.update_message(conversation_id, message);
        }
    }

    pub(super) fn append_cached_message_content(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        content_delta: &str,
        reasoning_delta: Option<&str>,
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.append_message_content(
                conversation_id,
                message_id,
                content_delta,
                reasoning_delta,
            );
        }
    }

    pub(super) fn insert_cached_branches(
        &self,
        conversation_id: ConversationId,
        messages: &[Message],
        activate: Option<MessageId>,
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.insert_branches(conversation_id, messages, activate);
        }
    }

    pub(super) fn update_cached_message_tool_calls(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_calls: &[ToolCallRecord],
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.update_message_tool_calls(conversation_id, message_id, tool_calls);
        }
    }

    pub(super) fn clear_cached_folder(&self, folder_id: FolderId) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.clear_folder(folder_id);
        }
    }

    pub(super) fn clear_cached_preset(&self, preset_id: PresetId) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.clear_preset(preset_id);
        }
    }
}
