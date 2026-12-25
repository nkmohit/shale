use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::Value;
use shale_core::{
    AttachmentKind, Conversation, ConversationId, ConversationTree, CoreEvent, FolderId,
    KnowledgeCitation, Message, MessageId, MessageStatus, ModelBinding, ReplyRating, TextOrigin,
    ToolCallRecord,
};

use super::*;

/// Estimated amortized per-node overhead across `ConversationTree`'s internal
/// `messages`, `children`, and `preferred_child` hash maps and child vectors.
const ESTIMATED_TREE_NODE_OVERHEAD_BYTES: usize = 96;

/// Approximate heap bytes owned by a JSON value, excluding the inline [`Value`] itself.
fn estimate_json_heap_bytes(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(text) => text.capacity(),
        Value::Array(items) => items.iter().fold(
            items
                .capacity()
                .saturating_mul(std::mem::size_of::<Value>()),
            |bytes, item| bytes.saturating_add(estimate_json_heap_bytes(item)),
        ),
        Value::Object(fields) => fields.iter().fold(0, |bytes: usize, (key, item)| {
            bytes
                .saturating_add(std::mem::size_of::<(String, Value)>())
                .saturating_add(key.capacity())
                .saturating_add(estimate_json_heap_bytes(item))
        }),
    }
}

pub(super) fn estimate_message_bytes(msg: &Message) -> usize {
    let mut bytes = std::mem::size_of::<Message>()
        .saturating_add(ESTIMATED_TREE_NODE_OVERHEAD_BYTES)
        .saturating_add(msg.content.capacity());
    if let Some(reasoning) = &msg.reasoning {
        bytes = bytes.saturating_add(reasoning.capacity());
    }
    if let Some(model_id) = &msg.model_id {
        bytes = bytes.saturating_add(model_id.capacity());
    }
    for att in &msg.attachments {
        bytes = bytes
            .saturating_add(std::mem::size_of_val(att))
            .saturating_add(att.name.capacity())
            .saturating_add(att.mime_type.capacity())
            .saturating_add(att.path.as_ref().map_or(0, String::capacity))
            .saturating_add(att.data_base64.as_ref().map_or(0, String::capacity))
            .saturating_add(att.blob_sha256.as_ref().map_or(0, String::capacity));
    }
    for tc in &msg.tool_calls {
        bytes = bytes
            .saturating_add(std::mem::size_of_val(tc))
            .saturating_add(tc.server_id.capacity())
            .saturating_add(tc.tool_name.capacity())
            .saturating_add(tc.provider_call_id.as_ref().map_or(0, String::capacity))
            .saturating_add(estimate_json_heap_bytes(&tc.arguments))
            .saturating_add(
                tc.provider_state
                    .as_ref()
                    .map_or(0, estimate_json_heap_bytes),
            );
        if let Some(output) = &tc.output {
            bytes = bytes
                .saturating_add(output.content.capacity())
                .saturating_add(
                    output
                        .structured_content
                        .as_ref()
                        .map_or(0, estimate_json_heap_bytes),
                );
        }
    }
    for citation in &msg.citations {
        bytes = bytes
            .saturating_add(std::mem::size_of_val(citation))
            .saturating_add(citation.folder_id.capacity())
            .saturating_add(citation.folder_name.capacity())
            .saturating_add(citation.relative_path.capacity())
            .saturating_add(citation.excerpt.capacity())
            .saturating_add(citation.url.as_ref().map_or(0, String::capacity))
            .saturating_add(citation.file_hash.as_ref().map_or(0, String::capacity));
    }
    if let MessageStatus::Error(err) = &msg.status {
        bytes = bytes.saturating_add(err.capacity());
    }
    bytes
}

pub(super) fn estimate_tree_bytes(tree: &ConversationTree) -> usize {
    let mut bytes = std::mem::size_of::<ConversationTree>()
        .saturating_add(tree.conversation().title.capacity());
    for msg in tree.all_messages() {
        bytes = bytes.saturating_add(estimate_message_bytes(msg));
    }
    bytes
}

fn count_in_progress(tree: &ConversationTree) -> usize {
    tree.all_messages()
        .filter(|msg| msg.status.is_in_progress())
        .count()
}

pub(super) struct CachedTreeEntry {
    tree: ConversationTree,
    last_used: u64,
    estimated_bytes: usize,
    /// Messages still being written. A reply counts from the moment its placeholder is
    /// inserted, through every tool round and approval prompt, until it is settled.
    in_progress_messages: usize,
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

/// Byte- and count-bounded LRU cache of open/recent [`ConversationTree`] instances
/// owned by [`EngineState`].
///
/// Mutations on a conversation apply incrementally to both the cached tree and SQLite,
/// avoiding O(N) full-tree SQLite reads and JSON deserialization on send, branch switch,
/// edit-and-branch, regenerate, fork, export, and re-selection, while capping total
/// retained heap memory across large conversations.
///
/// `global_epoch` is incremented on cross-lane global mutations (folder/preset deletion,
/// bulk imports) so an in-flight conversation task cannot re-insert a stale snapshot.
///
/// `versions` does the same per conversation. Streams, auto-titling, and token flushes
/// write SQLite first and then update the cached tree, outside the conversation's command
/// lane. When the tree is not cached that update has nothing to modify, so the version
/// records that any tree read earlier is out of date (see [`TreeCacheStamp`]).
///
/// Three kinds of tree stay even when they exceed the limits: the `shown` one, any with a
/// message in progress, and the one the current call is changing. Dropping another tree is
/// safe: what SQLite does not have is a finished reply that it refused, and
/// `load_tree_blocking` adds that one from [`StreamRegistry::unsaved`].
pub(super) struct TreeCache {
    entries: HashMap<ConversationId, CachedTreeEntry>,
    versions: HashMap<ConversationId, u64>,
    next_seq: u64,
    global_epoch: u64,
    capacity: usize,
    max_bytes: usize,
    total_bytes: usize,
    /// Conversation that each window opened most recently (`None` is the primary window).
    shown: HashMap<Option<WindowId>, ConversationId>,
}

impl TreeCache {
    pub(super) fn new(capacity: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::with_capacity(capacity.min(16)),
            versions: HashMap::new(),
            next_seq: 0,
            global_epoch: 0,
            capacity: capacity.max(1),
            max_bytes: max_bytes.max(1),
            total_bytes: 0,
            shown: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Measures every cached tree again, to compare with the running total.
    #[cfg(test)]
    pub(super) fn recounted_bytes(&self) -> usize {
        self.entries
            .values()
            .map(|entry| estimate_tree_bytes(&entry.tree))
            .sum()
    }

    #[cfg(test)]
    pub(super) fn contains(&self, id: ConversationId) -> bool {
        self.entries.contains_key(&id)
    }

    pub(super) fn tree_count(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn version_count(&self) -> usize {
        self.versions.len()
    }

    fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.next_seq
    }

    fn epoch(&self) -> u64 {
        self.global_epoch
    }

    /// Drops an entry and its share of `total_bytes`. The conversation's version stays, so
    /// trees read before an eviction are still recognised as out of date afterwards.
    fn remove_entry(&mut self, id: ConversationId) -> Option<ConversationTree> {
        let entry = self.entries.remove(&id)?;
        self.total_bytes = self.total_bytes.saturating_sub(entry.estimated_bytes);
        Some(entry.tree)
    }

    /// Drops least recently used trees until both limits hold or only trees that must stay
    /// are left. `protected` is the conversation the caller is working on.
    fn evict_to_budget(&mut self, protected: Option<ConversationId>) {
        while self.entries.len() > self.capacity || self.total_bytes > self.max_bytes {
            let victim = self
                .entries
                .iter()
                .filter(|&(&cid, entry)| {
                    Some(cid) != protected
                        && !self.shown.values().any(|&shown| shown == cid)
                        && entry.in_progress_messages == 0
                })
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(&cid, _)| cid);
            let Some(oldest_id) = victim else {
                break;
            };
            self.remove_entry(oldest_id);
        }
    }

    fn set_shown(&mut self, window_id: Option<WindowId>, id: ConversationId) {
        self.shown.insert(window_id, id);
        // The chat shown until now may be what keeps the cache over its budget.
        self.evict_to_budget(None);
    }

    /// Applies `change` to one cached message and accounts for the size difference, which
    /// `change` returns as the bytes `(before, after)`. Nothing else in the tree is measured.
    fn change_message(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        change: impl FnOnce(&mut Message) -> (usize, usize),
    ) {
        self.bump_version(conversation_id);
        let Some(entry) = self.entries.get_mut(&conversation_id) else {
            return;
        };
        let Some(message) = entry.tree.get_mut(message_id) else {
            return;
        };
        let was_in_progress = message.status.is_in_progress();
        let (before, after) = change(message);
        let is_in_progress = message.status.is_in_progress();

        entry.in_progress_messages = entry
            .in_progress_messages
            .saturating_sub(usize::from(was_in_progress))
            .saturating_add(usize::from(is_in_progress));
        entry.estimated_bytes = entry
            .estimated_bytes
            .saturating_sub(before)
            .saturating_add(after);
        self.total_bytes = self
            .total_bytes
            .saturating_sub(before)
            .saturating_add(after);
        self.evict_to_budget(Some(conversation_id));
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

    pub(super) fn get_cloned(&mut self, id: ConversationId) -> Option<ConversationTree> {
        let seq = self.bump_seq();
        let entry = self.entries.get_mut(&id)?;
        entry.last_used = seq;
        Some(entry.tree.clone())
    }

    fn take(&mut self, id: ConversationId) -> (Option<ConversationTree>, TreeCacheStamp) {
        let stamp = self.stamp(id);
        (self.remove_entry(id), stamp)
    }

    pub(super) fn insert(&mut self, tree: ConversationTree) {
        let id = tree.conversation().id;
        let seq = self.bump_seq();
        let estimated_bytes = estimate_tree_bytes(&tree);
        let in_progress_messages = count_in_progress(&tree);
        self.remove_entry(id);
        self.entries.insert(
            id,
            CachedTreeEntry {
                tree,
                last_used: seq,
                estimated_bytes,
                in_progress_messages,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(estimated_bytes);
        self.evict_to_budget(Some(id));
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
            self.remove_entry(id);
        }
    }

    fn remove(&mut self, id: ConversationId) {
        self.bump_version(id);
        self.remove_entry(id);
        self.shown.retain(|_, shown| *shown != id);
    }

    fn clear(&mut self) {
        self.global_epoch = self.global_epoch.saturating_add(1);
        self.entries.clear();
        self.total_bytes = 0;
        // Stamps taken before the epoch change can no longer match.
        self.versions.clear();
    }

    fn update_conversation(&mut self, conv: &Conversation) {
        self.bump_version(conv.id);
        if let Some(entry) = self.entries.get_mut(&conv.id) {
            let old_title_cap = entry.tree.conversation().title.capacity();
            entry.tree.set_conversation(conv.clone());
            let new_title_cap = entry.tree.conversation().title.capacity();
            entry.estimated_bytes = entry
                .estimated_bytes
                .saturating_sub(old_title_cap)
                .saturating_add(new_title_cap);
            self.total_bytes = self
                .total_bytes
                .saturating_sub(old_title_cap)
                .saturating_add(new_title_cap);
        }
    }

    /// Points the cached tree at the branch ending in `leaf`, leaving messages untouched.
    fn set_active_branch(&mut self, conversation_id: ConversationId, leaf: MessageId) {
        let Some(entry) = self.entries.get_mut(&conversation_id) else {
            return;
        };
        if entry.tree.switch_to_branch(leaf).is_err() {
            // The entry no longer matches SQLite, so drop it and reload on next use.
            self.remove_entry(conversation_id);
        }
    }

    pub(super) fn update_message(&mut self, conversation_id: ConversationId, msg: &Message) {
        self.change_message(conversation_id, msg.id, |slot| {
            let before = estimate_message_bytes(slot);
            *slot = msg.clone();
            (before, estimate_message_bytes(slot))
        });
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
            let old_bytes = estimate_message_bytes(slot);
            for cached in &mut slot.attachments {
                if cached.kind == AttachmentKind::Image
                    && cached.data_base64.is_some()
                    && let Some(cleaned) = message.attachments.iter().find(|a| a.id == cached.id)
                    && cached.data_base64 != cleaned.data_base64
                {
                    *cached = cleaned.clone();
                }
            }
            let new_bytes = estimate_message_bytes(slot);
            entry.estimated_bytes = entry
                .estimated_bytes
                .saturating_sub(old_bytes)
                .saturating_add(new_bytes);
            self.total_bytes = self
                .total_bytes
                .saturating_sub(old_bytes)
                .saturating_add(new_bytes);
        }
        self.evict_to_budget(Some(conversation_id));
    }

    fn update_rating(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        rating: Option<ReplyRating>,
    ) {
        self.bump_version(conversation_id);
        if let Some(entry) = self.entries.get_mut(&conversation_id) {
            entry.tree.set_rating(message_id, rating);
        }
    }

    pub(super) fn append_message_content(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        content_delta: &str,
        reasoning_delta: Option<&str>,
    ) {
        // Runs throughout a stream, so it compares only the two buffers it can grow.
        let text_bytes = |msg: &Message| {
            msg.content
                .capacity()
                .saturating_add(msg.reasoning.as_ref().map_or(0, String::capacity))
        };
        self.change_message(conversation_id, message_id, |slot| {
            let before = text_bytes(slot);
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
            (before, text_bytes(slot))
        });
    }

    fn insert_branches(
        &mut self,
        conversation_id: ConversationId,
        messages: &[Message],
        activate: Option<MessageId>,
        updated_at: Option<DateTime<Utc>>,
    ) {
        self.bump_version(conversation_id);
        let Some(entry) = self.entries.get_mut(&conversation_id) else {
            return;
        };
        if let Err(err) = entry.tree.insert_branches(messages.to_vec(), activate) {
            // The stored tree is complete, so reloading it repairs the cache.
            tracing::warn!(error = %err, "dropping cached tree after a failed branch insert");
            self.remove_entry(conversation_id);
            return;
        }
        if let Some(updated_at) = updated_at {
            entry.tree.conversation_mut().updated_at = updated_at;
        }
        let estimated_bytes = estimate_tree_bytes(&entry.tree);
        self.total_bytes = self
            .total_bytes
            .saturating_sub(entry.estimated_bytes)
            .saturating_add(estimated_bytes);
        entry.estimated_bytes = estimated_bytes;
        entry.in_progress_messages = count_in_progress(&entry.tree);
        self.evict_to_budget(Some(conversation_id));
    }

    fn update_message_tool_calls(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        tool_calls: &[ToolCallRecord],
    ) {
        self.change_message(conversation_id, message_id, |slot| {
            let before = estimate_message_bytes(slot);
            slot.tool_calls = tool_calls.to_vec();
            (before, estimate_message_bytes(slot))
        });
    }

    fn update_message_citations(
        &mut self,
        conversation_id: ConversationId,
        message_id: MessageId,
        citations: &[KnowledgeCitation],
    ) {
        self.change_message(conversation_id, message_id, |slot| {
            let before = estimate_message_bytes(slot);
            slot.citations = citations.to_vec();
            (before, estimate_message_bytes(slot))
        });
    }

    fn remove_subtree(&mut self, conversation_id: ConversationId, message_id: MessageId) {
        self.bump_version(conversation_id);
        let Some(entry) = self.entries.get_mut(&conversation_id) else {
            return;
        };
        if entry.tree.remove_subtree(message_id).is_err() {
            // The cached tree disagrees with SQLite: reload it on next use.
            self.remove_entry(conversation_id);
            return;
        }
        let estimated_bytes = estimate_tree_bytes(&entry.tree);
        self.total_bytes = self
            .total_bytes
            .saturating_sub(entry.estimated_bytes)
            .saturating_add(estimated_bytes);
        entry.estimated_bytes = estimated_bytes;
        entry.in_progress_messages = count_in_progress(&entry.tree);
        self.evict_to_budget(Some(conversation_id));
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

    /// Cached chats keep the ID of a deleted preset, as the stored ones do. By it they know that
    /// they must stay local, and which servers the preset was limited to.
    fn note_deleted_preset(&mut self) {
        self.global_epoch = self.global_epoch.saturating_add(1);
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
            None => match task_state.load_tree_blocking(conversation_id) {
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
                updated.push((msg.id, msg.usage, msg.latency, msg.pricing));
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
            for (mid, usage, latency, pricing) in reconciled {
                state.emit(CoreEvent::StreamFinished {
                    conversation_id,
                    message_id: mid,
                    usage,
                    latency,
                    pricing,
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

    /// Reads a whole conversation from SQLite (blocking). Use this for every tree that is shown or cached.
    pub(super) fn load_tree_blocking(
        &self,
        conversation_id: ConversationId,
    ) -> shale_store::StoreResult<ConversationTree> {
        loop {
            let unsaved_before: Vec<MessageId> = self
                .streams
                .lock()
                .map(|reg| reg.unsaved_in(conversation_id).map(|msg| msg.id).collect())
                .unwrap_or_default();
            let mut tree = self.store.load_tree(conversation_id)?;
            #[cfg(test)]
            self.run_after_tree_load_hook();
            let Ok(reg) = self.streams.lock() else {
                return Ok(tree);
            };
            // A reply that was saved during the read is no longer on the list, and `tree` may
            // still hold its old text. The row is complete now, so read it again.
            if unsaved_before.iter().all(|id| reg.unsaved.contains_key(id)) {
                reg.overlay_unsaved(conversation_id, &mut tree);
                return Ok(tree);
            }
        }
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

    /// Returns the model that a cached chat continues with, or `None` if it is not cached.
    pub(super) fn cached_bound_model(
        &self,
        conversation_id: ConversationId,
    ) -> Option<Option<ModelBinding>> {
        let cache = self.tree_cache.lock().ok()?;
        let entry = cache.entries.get(&conversation_id)?;
        Some(entry.tree.bound_model())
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

    /// Records that a window is about to show this conversation, so its tree stays cached
    /// and the one shown before may be dropped.
    pub(super) fn mark_conversation_shown(
        &self,
        window_id: Option<WindowId>,
        conversation_id: ConversationId,
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.set_shown(window_id, conversation_id);
        }
    }

    /// Lets go of the conversation that a closed window showed.
    pub(super) fn forget_shown_conversation(&self, window_id: Option<WindowId>) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.shown.remove(&window_id);
            cache.evict_to_budget(None);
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

    /// Returns the deduplicated subset of `ids` currently held in the tree cache so bulk updates
    /// only refresh open/cached conversations instead of issuing N+1 queries for uncached rows.
    pub(super) fn cached_conversation_ids_in(&self, ids: &[ConversationId]) -> Vec<ConversationId> {
        let Ok(cache) = self.tree_cache.lock() else {
            return Vec::new();
        };
        let mut seen = std::collections::HashSet::new();
        ids.iter()
            .copied()
            .filter(|id| seen.insert(*id) && cache.entries.contains_key(id))
            .collect()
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

    pub(super) fn update_cached_rating(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        rating: Option<ReplyRating>,
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.update_rating(conversation_id, message_id, rating);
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
        updated_at: Option<DateTime<Utc>>,
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.insert_branches(conversation_id, messages, activate, updated_at);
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

    pub(super) fn update_cached_message_citations(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        citations: &[KnowledgeCitation],
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.update_message_citations(conversation_id, message_id, citations);
        }
    }

    pub(super) fn remove_cached_subtree(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.remove_subtree(conversation_id, message_id);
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

    pub(super) fn note_deleted_preset(&self) {
        if let Ok(mut cache) = self.tree_cache.lock() {
            cache.note_deleted_preset();
        }
    }
}
