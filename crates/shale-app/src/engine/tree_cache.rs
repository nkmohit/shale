use std::collections::HashMap;
use std::sync::Arc;

use shale_core::{
    AttachmentKind, Conversation, ConversationId, ConversationTree, CoreEvent, FolderId, Message,
    MessageId, MessageStatus, PresetId, TextOrigin, ToolCallRecord,
};

use super::*;

pub(super) struct CachedTreeEntry {
    tree: ConversationTree,
    last_used: u64,
}

/// Cache state captured before a conversation's tree is read or taken.
///
/// The tree may be cached again only if nothing changed in between, which is what
/// [`EngineState::cache_loaded_tree_if_fresh`] checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct TreeCacheStamp {
    global_epoch: u64,
    version: u64,
}

/// Bounded LRU cache of open/recent [`ConversationTree`] instances owned by [`EngineState`].
///
/// Mutations on a conversation apply incrementally to both the cached tree and SQLite,
/// avoiding O(N) full-tree SQLite reads and JSON deserialization on send, branch switch,
/// edit-and-branch, regenerate, fork, export, and re-selection.
///
/// `global_epoch` is incremented on cross-lane global mutations (folder/preset deletion,
/// bulk imports) so an in-flight conversation task cannot re-insert a stale snapshot.
///
/// `versions` does the same per conversation. Streams, auto-titling, and token flushes
/// write SQLite first and then update the cached tree, outside the conversation's command
/// lane. When the tree is not cached that update has nothing to modify, so the version
/// records that any tree read earlier is out of date (see [`TreeCacheStamp`]).
pub(super) struct TreeCache {
    entries: HashMap<ConversationId, CachedTreeEntry>,
    versions: HashMap<ConversationId, u64>,
    next_seq: u64,
    global_epoch: u64,
    capacity: usize,
}

impl TreeCache {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::with_capacity(capacity),
            versions: HashMap::new(),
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

    fn stamp(&self, id: ConversationId) -> TreeCacheStamp {
        TreeCacheStamp {
            global_epoch: self.global_epoch,
            version: self.versions.get(&id).copied().unwrap_or(0),
        }
    }

    /// Marks every tree of `id` read before this call as out of date. Must run even
    /// when the conversation has no cached entry.
    fn bump_version(&mut self, id: ConversationId) {
        let version = self.versions.entry(id).or_insert(0);
        *version = version.saturating_add(1);
    }

    fn get_cloned(&mut self, id: ConversationId) -> Option<ConversationTree> {
        let seq = self.bump_seq();
        let entry = self.entries.get_mut(&id)?;
        entry.last_used = seq;
        Some(entry.tree.clone())
    }

    fn take(&mut self, id: ConversationId) -> (Option<ConversationTree>, TreeCacheStamp) {
        let stamp = self.stamp(id);
        let tree = self.entries.remove(&id).map(|e| e.tree);
        (tree, stamp)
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

    fn insert_loaded_if_fresh(&mut self, tree: ConversationTree, expected: TreeCacheStamp) {
        let id = tree.conversation().id;
        if self.stamp(id) == expected {
            self.insert(tree);
        } else {
            // Neither `tree` nor an entry that predates the caller's own SQLite writes
            // can be trusted, so the next access reloads from SQLite.
            self.entries.remove(&id);
        }
    }

    fn remove(&mut self, id: ConversationId) {
        self.bump_version(id);
        self.entries.remove(&id);
    }

    fn clear(&mut self) {
        self.global_epoch = self.global_epoch.saturating_add(1);
        self.entries.clear();
        // Stamps taken before the epoch change can no longer match.
        self.versions.clear();
    }

    fn update_conversation(&mut self, conv: &Conversation) {
        self.bump_version(conv.id);
        if let Some(entry) = self.entries.get_mut(&conv.id) {
            *entry.tree.conversation_mut() = conv.clone();
        }
    }

    /// Points the cached tree at the branch ending in `leaf`, leaving messages untouched.
    fn set_active_branch(&mut self, conversation_id: ConversationId, leaf: MessageId) {
        let Some(entry) = self.entries.get_mut(&conversation_id) else {
            return;
        };
        if entry.tree.switch_to_branch(leaf).is_err() {
            // The entry no longer matches SQLite, so drop it and reload on next use.
            self.entries.remove(&conversation_id);
        }
    }

    fn update_message(&mut self, conversation_id: ConversationId, msg: &Message) {
        self.bump_version(conversation_id);
        if let Some(entry) = self.entries.get_mut(&conversation_id)
            && let Some(slot) = entry.tree.get_mut(msg.id)
        {
            *slot = msg.clone();
        }
    }

    /// Replaces cached image data with the cleaned images in `history`, so that the next turn
    /// does not have to rotate and encode them again.
    ///
    /// SQLite is not changed, so trees read earlier stay valid and the version is not bumped.
    /// Images missing from `history` could not be cleaned and are left as they are.
    fn update_cleaned_images(&mut self, conversation_id: ConversationId, history: &[Message]) {
        let Some(entry) = self.entries.get_mut(&conversation_id) else {
            return;
        };
        for message in history.iter().filter(|msg| !msg.attachments.is_empty()) {
            let Some(slot) = entry.tree.get_mut(message.id) else {
                continue;
            };
            for cached in &mut slot.attachments {
                if cached.kind == AttachmentKind::Image
                    && let Some(cleaned) = message.attachments.iter().find(|a| a.id == cached.id)
                    && cached.data_base64 != cleaned.data_base64
                {
                    *cached = cleaned.clone();
                }
            }
        }
    }

    fn append_message_content(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        content_delta: &str,
        reasoning_delta: Option<&str>,
    ) {
        self.bump_version(conversation_id);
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

    fn update_message_tool_calls(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_calls: &[ToolCallRecord],
    ) {
        self.bump_version(conversation_id);
        if let Some(entry) = self.entries.get_mut(&conversation_id)
            && let Some(slot) = entry.tree.get_mut(message_id)
        {
            slot.tool_calls = tool_calls.to_vec();
        }
    }

    fn update_message_outside_origins(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        origins: &[TextOrigin],
    ) {
        self.bump_version(conversation_id);
        if let Some(entry) = self.entries.get_mut(&conversation_id)
            && let Some(slot) = entry.tree.get_mut(message_id)
        {
            slot.outside_origins = Some(origins.to_vec());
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

/// Settles one in-progress message that no longer has a live stream, in SQLite and `tree`.
///
/// If the stream registry still holds the message's terminal snapshot, `tree` was simply
/// read too early: the finished reply is restored instead of being marked `Cancelled`.
/// Returns whether the message was cancelled.
fn settle_in_progress_message(
    state: &EngineState,
    tree: &mut ConversationTree,
    message_id: MessageId,
) -> shale_store::StoreResult<bool> {
    if let Some(finished) = state.terminal_message(tree.conversation().id, message_id) {
        // Normally a no-op rewrite; it repairs the row if the stream's own final write failed.
        state.store.update_message(&finished)?;
        if let Some(msg) = tree.get_mut(message_id) {
            *msg = finished;
        }
        return Ok(false);
    }
    state
        .store
        .update_message_status(message_id, &MessageStatus::Cancelled)?;
    if let Some(msg) = tree.get_mut(message_id) {
        msg.status = MessageStatus::Cancelled;
    }
    Ok(true)
}

pub(super) fn reconcile_tree_in_progress_messages(
    state: &EngineState,
    tree: &mut ConversationTree,
) -> shale_store::StoreResult<()> {
    let stale_ids: Vec<MessageId> = tree
        .all_messages()
        .filter(|m| m.status.is_in_progress())
        .map(|m| m.id)
        .collect();
    for mid in stale_ids {
        settle_in_progress_message(state, tree, mid)?;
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

    let (cached, stamp) = state.take_cached_tree(conversation_id);
    let task_state = Arc::clone(state);
    match tokio::task::spawn_blocking(move || {
        let mut updated = Vec::new();
        let mut tree = match cached {
            Some(tree) => tree,
            None => match task_state.store.load_tree(conversation_id) {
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
            if settle_in_progress_message(&task_state, &mut tree, mid)?
                && let Some(msg) = tree.get(mid)
            {
                updated.push((msg.id, msg.usage, msg.latency));
            }
        }
        Ok::<_, shale_store::StoreError>((Some(tree), updated))
    })
    .await
    {
        Ok(Ok((maybe_tree, reconciled))) => {
            if let Some(tree) = maybe_tree {
                state.cache_loaded_tree_if_fresh(tree, stamp);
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

    /// Captures the cache state for a conversation. Call this before reading its tree.
    pub(super) fn tree_cache_stamp(&self, conversation_id: ConversationId) -> TreeCacheStamp {
        self.tree_cache
            .lock()
            .map_or(TreeCacheStamp::default(), |cache| {
                cache.stamp(conversation_id)
            })
    }

    /// Reads a whole conversation from SQLite (blocking).
    pub(super) fn load_tree_blocking(
        &self,
        conversation_id: ConversationId,
    ) -> shale_store::StoreResult<ConversationTree> {
        let tree = self.store.load_tree(conversation_id)?;
        #[cfg(test)]
        self.run_after_tree_load_hook();
        Ok(tree)
    }

    #[cfg(test)]
    fn run_after_tree_load_hook(&self) {
        let hook = self
            .after_tree_load_hook
            .lock()
            .expect("lock tree load hook")
            .take();
        if let Some(hook) = hook {
            hook();
        }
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
    ) -> (Option<ConversationTree>, TreeCacheStamp) {
        self.tree_cache
            .lock()
            .map_or((None, TreeCacheStamp::default()), |mut cache| {
                cache.take(conversation_id)
            })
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

    /// Caches the tree of a conversation that was just created, unless a folder, preset,
    /// or import change happened since `expected_epoch`. A tree that was read from SQLite
    /// or taken from the cache must use [`Self::cache_loaded_tree_if_fresh`].
    pub(super) fn cache_tree_if_fresh(&self, tree: ConversationTree, expected_epoch: u64) {
        let cid = tree.conversation().id;
        if self.is_conversation_deleted(cid) {
            return;
        }
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.insert_if_fresh(tree, expected_epoch);
        }
    }

    /// Caches a tree that was read from SQLite or taken from the cache after `stamp` was
    /// captured. If the conversation changed since then, the tree is dropped instead.
    pub(super) fn cache_loaded_tree_if_fresh(&self, tree: ConversationTree, stamp: TreeCacheStamp) {
        let cid = tree.conversation().id;
        if self.is_conversation_deleted(cid) {
            return;
        }
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.insert_loaded_if_fresh(tree, stamp);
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

    pub(super) fn set_cached_active_branch(
        &self,
        conversation_id: ConversationId,
        leaf: MessageId,
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.set_active_branch(conversation_id, leaf);
        }
    }

    pub(super) fn update_cached_message(&self, conversation_id: ConversationId, message: &Message) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.update_message(conversation_id, message);
        }
    }

    pub(super) fn cache_cleaned_images(
        &self,
        conversation_id: ConversationId,
        history: &[Message],
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.update_cleaned_images(conversation_id, history);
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

    pub(super) fn update_cached_message_outside_origins(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        origins: &[TextOrigin],
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.update_message_outside_origins(conversation_id, message_id, origins);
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
