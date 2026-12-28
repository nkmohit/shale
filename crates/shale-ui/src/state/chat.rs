//! The open conversation: its active branch, streaming replies, pending approvals and reloads.

use std::collections::HashMap;

use shale_core::{
    AttachmentId, ConversationId, ConversationTree, ImageUsage, Message, MessageId, MessageStatus,
    NotificationLevel, Role, TokenEstimator, TokenUsage, ToolCallId, estimate_message_tokens,
    estimate_message_tokens_without_images, inline_image_data,
};

use super::ShaleUiState;
use super::types::{AppMode, PendingSend, next_create_conversation_request_id};

/// Precomputed per-row metadata for a single node on the active conversation path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivePathNode {
    /// Stable message identifier for this row.
    pub message_id: MessageId,
    /// Zero-based index of this message among its siblings under the same parent.
    pub sibling_index: usize,
    /// Total number of siblings under the same parent (`>= 1` when present in the tree).
    pub sibling_count: usize,
    /// Preceding sibling ID when `sibling_index > 0`.
    pub prev_sibling_id: Option<MessageId>,
    /// Following sibling ID when `sibling_index + 1 < sibling_count`.
    pub next_sibling_id: Option<MessageId>,
}

/// Cached root-to-active-leaf path and derived per-thread render metadata.
///
/// Recomputed once per tree update, branch switch, or tool-call approval change
/// so frame rendering performs `O(1)` lookups with zero per-row path walks or
/// sibling `Vec` allocations.
#[derive(Debug, Clone, Default)]
pub(super) struct ActivePathCache {
    pub(super) valid: bool,
    pub(super) conversation_id: Option<ConversationId>,
    pub(super) active_leaf: Option<MessageId>,
    pub(super) tree_len: usize,
    nodes: Vec<ActivePathNode>,
    pub(super) row_index_by_id: HashMap<MessageId, usize>,
    first_branched_row: Option<usize>,
    first_pending_tool_call: Option<(MessageId, ToolCallId)>,
    pub(super) active_usage: TokenUsage,
    pub(super) active_cost_usd: f64,
    pub(super) active_unknown_costs: usize,
    /// Estimate of the path without [`Self::history_images`].
    pub(super) history_tokens: usize,
    /// Images on the path that are sent as pixels. Their cost depends on the selected model.
    pub(super) history_images: Vec<AttachmentId>,
    /// For each row, the images of all messages above it, and one more entry for all rows.
    pub(super) images_before_row: Vec<ImageUsage>,
    /// Message last known to be generating anywhere in the tree, on or off the active path.
    /// Readers must re-check its status, which changes in place without a rebuild.
    pub(super) generating_message_id: Option<MessageId>,
    /// Latest message on the active path known to be generating.
    pub(super) active_streaming_message_id: Option<MessageId>,
    /// Row whose sibling group contains the generating branch, when that branch is not the
    /// one being viewed.
    generating_branch_row: Option<usize>,
    streaming_tokens: Option<StreamingTokenEstimate>,
    streaming_token_scans: u64,
    pub(super) rebuild_count: u64,
}

/// Running token estimate of the message currently receiving stream deltas, so each delta
/// updates [`ActivePathCache::history_tokens`] in `O(|delta|)` instead of rescanning the message.
#[derive(Debug, Clone, Copy)]
struct StreamingTokenEstimate {
    pub(super) message_id: MessageId,
    pub(super) content: TokenEstimator,
    pub(super) reasoning: TokenEstimator,
}

impl StreamingTokenEstimate {
    fn scan(msg: &Message) -> Self {
        Self {
            message_id: msg.id,
            content: TokenEstimator::from_text(&msg.content),
            reasoning: TokenEstimator::from_text(msg.reasoning.as_deref().unwrap_or_default()),
        }
    }

    /// Whether this estimate still describes `msg`. The length checks catch text added or
    /// removed outside the delta path (`active_tree` is public) without rescanning it.
    fn matches(&self, msg: &Message) -> bool {
        self.message_id == msg.id
            && msg.status == MessageStatus::Streaming
            && self.content.byte_len() == msg.content.len()
            && self.reasoning.byte_len() == msg.reasoning.as_deref().map_or(0, str::len)
    }

    fn tokens(&self) -> usize {
        self.content
            .tokens()
            .saturating_add(self.reasoning.tokens())
    }
}

impl ActivePathCache {
    /// Records `message_id` as generating and, if it is off the active path, finds the row
    /// where its branch leaves the path by walking up its ancestors in `O(depth)` time.
    pub(super) fn track_generating_message(
        &mut self,
        tree: &ConversationTree,
        message_id: MessageId,
    ) {
        self.generating_message_id = Some(message_id);
        self.generating_branch_row = None;
        if self.row_index_by_id.contains_key(&message_id) {
            self.active_streaming_message_id = Some(message_id);
            return;
        }
        let mut cursor = message_id;
        for _ in 0..tree.len() {
            let Some(msg) = tree.get(cursor) else {
                return;
            };
            let sibling_row = match msg.parent_id {
                // A different root: the branches split at the first row.
                None => Some(0),
                Some(parent_id) => self.row_index_by_id.get(&parent_id).map(|row| row + 1),
            };
            if let Some(row) = sibling_row {
                self.generating_branch_row = (row < self.nodes.len()).then_some(row);
                return;
            }
            let Some(parent_id) = msg.parent_id else {
                return;
            };
            cursor = parent_id;
        }
    }

    /// Appends a stream delta to `msg`, an active-path message already counted in
    /// `history_tokens`, and applies the resulting token change.
    ///
    /// The first delta scans the existing message once; later ones only scan the delta.
    pub(super) fn append_stream_delta(
        &mut self,
        msg: &mut Message,
        text_delta: &str,
        reasoning_delta: Option<&str>,
    ) {
        let mut estimate = match self.streaming_tokens.take() {
            Some(estimate) if estimate.matches(msg) => estimate,
            _ => {
                self.streaming_token_scans = self.streaming_token_scans.saturating_add(1);
                // Entering `Streaming` can itself change the estimate, because reasoning
                // only counts while a message is in flight.
                let before = estimate_message_tokens(msg);
                msg.status = MessageStatus::Streaming;
                self.replace_history_tokens(before, estimate_message_tokens(msg));
                StreamingTokenEstimate::scan(msg)
            }
        };

        let before = estimate.tokens();
        append_delta_text(msg, text_delta, reasoning_delta);
        estimate.content.push_str(text_delta);
        estimate
            .reasoning
            .push_str(reasoning_delta.unwrap_or_default());
        self.replace_history_tokens(before, estimate.tokens());
        self.streaming_tokens = Some(estimate);
    }

    pub(super) fn replace_history_tokens(&mut self, before: usize, after: usize) {
        self.history_tokens = self
            .history_tokens
            .saturating_sub(before)
            .saturating_add(after);
    }

    pub(super) fn is_fresh_for(&self, tree: Option<&ConversationTree>) -> bool {
        if !self.valid {
            return false;
        }
        match tree {
            None => {
                self.conversation_id.is_none() && self.active_leaf.is_none() && self.tree_len == 0
            }
            Some(t) => {
                self.conversation_id == Some(t.conversation().id)
                    && self.active_leaf == t.conversation().active_leaf
                    && self.tree_len == t.len()
            }
        }
    }

    pub(super) fn rebuild_from(&mut self, tree: Option<&ConversationTree>) {
        self.nodes.clear();
        self.row_index_by_id.clear();
        self.first_branched_row = None;
        self.first_pending_tool_call = None;
        self.active_usage = TokenUsage::default();
        self.active_cost_usd = 0.0;
        self.active_unknown_costs = 0;
        self.history_tokens = 0;
        self.history_images.clear();
        self.images_before_row.clear();
        self.images_before_row.push(ImageUsage::default());
        self.generating_message_id = None;
        self.active_streaming_message_id = None;
        self.generating_branch_row = None;
        self.streaming_tokens = None;

        match tree {
            None => {
                self.conversation_id = None;
                self.active_leaf = None;
                self.tree_len = 0;
            }
            Some(t) => {
                self.conversation_id = Some(t.conversation().id);
                self.active_leaf = t.conversation().active_leaf;
                self.tree_len = t.len();

                let (usage, cost_usd) = t.active_path_usage_and_cost();
                self.active_usage = usage;
                self.active_cost_usd = cost_usd;
                self.active_unknown_costs = t.active_path_unknown_costs();

                let path = t.current_active_path();
                self.nodes.reserve(path.len());
                self.row_index_by_id.reserve(path.len());

                for (ix, msg) in path.into_iter().enumerate() {
                    self.history_tokens = self
                        .history_tokens
                        .saturating_add(estimate_message_tokens_without_images(msg));
                    self.history_images.extend(
                        msg.attachments
                            .iter()
                            .filter(|attachment| inline_image_data(attachment).is_some())
                            .map(|attachment| attachment.id),
                    );
                    // Images of other roles are never sent.
                    let sent_images = msg
                        .attachments
                        .iter()
                        .filter(|_| msg.role == Role::User)
                        .map(ImageUsage::of)
                        .fold(self.images_before_row[ix], ImageUsage::plus);
                    self.images_before_row.push(sent_images);
                    let (sibling_index, sibling_count, siblings) = t.sibling_slice(msg.id);
                    let prev_sibling_id = sibling_index
                        .checked_sub(1)
                        .and_then(|prev_ix| siblings.get(prev_ix).copied());
                    let next_sibling_id = siblings.get(sibling_index + 1).copied();

                    if self.first_branched_row.is_none() && sibling_count > 1 {
                        self.first_branched_row = Some(ix);
                    }
                    if msg.status.is_in_progress() {
                        self.active_streaming_message_id = Some(msg.id);
                        if self.first_pending_tool_call.is_none()
                            && let Some(tc) = msg
                                .tool_calls
                                .iter()
                                .find(|tc| tc.approval == shale_core::ToolApprovalState::Pending)
                        {
                            self.first_pending_tool_call = Some((msg.id, tc.id));
                        }
                    }

                    self.nodes.push(ActivePathNode {
                        message_id: msg.id,
                        sibling_index,
                        sibling_count,
                        prev_sibling_id,
                        next_sibling_id,
                    });
                    self.row_index_by_id.insert(msg.id, ix);
                }

                // The engine runs at most one stream per conversation, so the newest
                // in-progress message is the live one.
                if let Some(generating) = t
                    .all_messages()
                    .filter(|msg| msg.status.is_in_progress())
                    .max_by_key(|msg| msg.created_at)
                {
                    self.track_generating_message(t, generating.id);
                }
            }
        }

        let target_cap = self.nodes.len().max(64);
        if self.nodes.capacity() > target_cap.saturating_mul(4) {
            self.nodes.shrink_to(target_cap);
        }
        if self.row_index_by_id.capacity() > target_cap.saturating_mul(4) {
            self.row_index_by_id.shrink_to(target_cap);
        }

        self.valid = true;
        self.rebuild_count = self.rebuild_count.saturating_add(1);
    }
}

/// Appends streamed text to `msg` and marks it as streaming.
pub(super) fn append_delta_text(
    msg: &mut Message,
    text_delta: &str,
    reasoning_delta: Option<&str>,
) {
    msg.content.push_str(text_delta);
    if let Some(reasoning_delta) = reasoning_delta {
        msg.reasoning
            .get_or_insert_with(String::new)
            .push_str(reasoning_delta);
    }
    msg.status = MessageStatus::Streaming;
}

impl ShaleUiState {
    /// Marks the cached active path, sibling metadata, and branch map dirty so the next read recomputes them.
    pub fn invalidate_active_path_cache(&mut self) {
        self.active_path_cache.get_mut().valid = false;
        self.invalidate_branch_map_cache();
    }

    /// Recomputes the cached active path, per-node sibling metadata, first branched row,
    /// first pending tool call, and active-path usage/cost from the current [`Self::active_tree`],
    /// and invalidates the inspector branch-map cache.
    pub fn rebuild_active_path_cache(&mut self) {
        self.active_path_cache
            .get_mut()
            .rebuild_from(self.active_tree.as_ref());
        self.invalidate_branch_map_cache();
    }

    /// Clears per-conversation disclosure sets, stale in-chat find match buffers, and
    /// cached branch-map nodes when switching away from or closing a conversation.
    pub(super) fn clear_per_conversation_ephemeral_state(&mut self) {
        self.expanded_reasoning.clear();
        self.expanded_error_details.clear();
        self.expanded_tool_outputs.clear();
        self.expanded_tool_args.clear();
        self.staged_always_allow.clear();
        self.in_chat_find_auto_expanded_reasoning.clear();
        self.in_chat_find_auto_expanded_tool_outputs.clear();
        if !self.in_chat_find_open {
            self.in_chat_find_matches.clear();
            self.in_chat_find_matches.shrink_to_fit();
            self.in_chat_find_matches_by_message.clear();
            self.in_chat_find_matches_by_message.shrink_to_fit();
            self.in_chat_find_matched_rows.clear();
            self.in_chat_find_matched_rows.shrink_to_fit();
            self.in_chat_find_current = 0;
        }
        self.clear_branch_map_cache();
        self.clear_inspected_message_state();
    }

    pub(super) fn ensure_active_path_cache(&self) {
        let is_fresh = self
            .active_path_cache
            .borrow()
            .is_fresh_for(self.active_tree.as_ref());
        if !is_fresh {
            self.active_path_cache
                .borrow_mut()
                .rebuild_from(self.active_tree.as_ref());
        }
    }

    /// Returns the cached [`ActivePathNode`] at `row_ix` along the active branch in `O(1)` time.
    #[must_use]
    pub fn active_path_node(&self, row_ix: usize) -> Option<ActivePathNode> {
        self.ensure_active_path_cache();
        self.active_path_cache.borrow().nodes.get(row_ix).copied()
    }

    /// Returns the `O(1)` cached row index of `message_id` on the active branch, if present.
    #[must_use]
    pub fn active_row_index(&self, message_id: MessageId) -> Option<usize> {
        self.ensure_active_path_cache();
        self.active_path_cache
            .borrow()
            .row_index_by_id
            .get(&message_id)
            .copied()
    }

    /// Returns the cached row index of the first message on the active path with multiple siblings.
    #[must_use]
    pub fn first_branched_row(&self) -> Option<usize> {
        self.ensure_active_path_cache();
        self.active_path_cache.borrow().first_branched_row
    }

    /// Returns the last message on the active path that has sibling branches (`sibling_count > 1`).
    #[must_use]
    pub fn last_branched_node(&self) -> Option<ActivePathNode> {
        self.ensure_active_path_cache();
        self.active_path_cache
            .borrow()
            .nodes
            .iter()
            .rev()
            .find(|node| node.sibling_count > 1)
            .copied()
    }

    /// Returns the cached first pending [`ToolCallId`] along the active path, if any.
    #[must_use]
    pub fn first_pending_tool_call_id(&self) -> Option<ToolCallId> {
        self.ensure_active_path_cache();
        self.active_path_cache
            .borrow()
            .first_pending_tool_call
            .map(|(_, tc_id)| tc_id)
    }

    /// Returns the cached aggregated token usage and USD cost along the active branch in `O(1)` time.
    #[must_use]
    pub fn active_path_usage_and_cost(&self) -> (TokenUsage, f64) {
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        (cache.active_usage, cache.active_cost_usd)
    }

    /// Counts the replies of the active branch that its session cost leaves out, because their
    /// cost is unknown.
    #[must_use]
    pub fn active_path_unknown_costs(&self) -> usize {
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        cache.active_unknown_costs
    }

    /// Returns the cached estimated history tokens along the active branch in `O(1)` time.
    #[must_use]
    pub fn active_history_tokens(&self) -> usize {
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        let rule = self.image_token_rule();
        cache
            .history_images
            .iter()
            .fold(cache.history_tokens, |total, &id| {
                total.saturating_add(self.context_gauge.image_tokens(id, rule))
            })
    }

    /// Number of times a stream delta had to scan a whole message to start its running token
    /// estimate (diagnostic/test metric). Stays at one per uninterrupted response.
    #[must_use]
    pub fn streaming_token_scans(&self) -> u64 {
        self.active_path_cache.borrow().streaming_token_scans
    }

    /// Marks `conversation_id` as actively compacting and updates [`Self::compaction_in_progress`].
    pub fn begin_compaction(&mut self, conversation_id: ConversationId) {
        self.compacting_conversation_id = Some(conversation_id);
        self.sync_compaction_in_progress();
    }

    /// Synchronizes [`Self::compaction_in_progress`] with whether the currently viewed
    /// conversation is the one undergoing compaction.
    pub fn sync_compaction_in_progress(&mut self) {
        let active_id = self.active_tree.as_ref().map(|t| t.conversation().id);
        self.compaction_in_progress = self.compacting_conversation_id.is_some()
            && active_id == self.compacting_conversation_id;
    }

    /// Returns how many times the active-path cache has been rebuilt.
    #[must_use]
    pub fn active_path_cache_rebuilds(&self) -> u64 {
        self.active_path_cache.borrow().rebuild_count
    }

    /// Returns the ordered messages along the active branch of the selected conversation.
    #[must_use]
    pub fn active_messages(&self) -> Vec<&Message> {
        let Some(tree) = self.active_tree.as_ref() else {
            return Vec::new();
        };
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        let mut out = Vec::with_capacity(cache.nodes.len());
        for node in &cache.nodes {
            if let Some(msg) = tree.get(node.message_id) {
                out.push(msg);
            }
        }
        out
    }

    /// Returns the number of rows currently rendered in the active chat thread in `O(1)` time.
    #[must_use]
    pub fn active_message_count(&self) -> usize {
        self.ensure_active_path_cache();
        self.active_path_cache.borrow().nodes.len()
    }

    /// Returns the active conversation's ID, if a conversation is currently loaded.
    #[must_use]
    pub fn active_conversation_id(&self) -> Option<ConversationId> {
        self.active_tree.as_ref().map(|t| t.conversation().id)
    }

    /// Conversation to reload after this window missed engine events.
    ///
    /// Prefers a selection still in flight: reloading the old active conversation
    /// instead would supersede that selection and lose the user's click.
    #[must_use]
    pub fn resync_conversation_id(&self) -> Option<ConversationId> {
        self.pending_conversation_id
            .or_else(|| self.active_conversation_id())
    }

    /// Starts a resync after this window missed engine events and returns the conversation
    /// to reload. If that is not the open one, the open one is remembered for
    /// [`Self::take_deferred_resync`].
    pub fn begin_lag_resync(&mut self) -> Option<ConversationId> {
        let target = self.resync_conversation_id();
        self.unrefreshed_conversation_id = self
            .active_conversation_id()
            .filter(|open_id| Some(*open_id) != target);
        target
    }

    /// Returns the open conversation that a lag resync skipped, once this window no longer
    /// waits for another one. Loading it any earlier would supersede the awaited selection
    /// or send a queued first message to the wrong conversation.
    pub fn take_deferred_resync(&mut self) -> Option<ConversationId> {
        if self.pending_conversation_id.is_some() {
            return None;
        }
        self.unrefreshed_conversation_id
            .take()
            .filter(|id| self.active_conversation_id() == Some(*id))
    }

    /// Returns the active conversation title, or `"New chat"` when empty.
    #[must_use]
    pub fn active_conversation_title(&self) -> &str {
        self.active_tree
            .as_ref()
            .map_or("New chat", |tree| tree.conversation().title.as_str())
    }

    /// Returns `true` if a reply is pending or streaming on any branch of the active conversation.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.streaming_message_id().is_some()
    }

    /// Returns the currently streaming message ID, if any.
    ///
    /// Prefers a message on the active path, then falls back to a reply still generating on
    /// another branch so Stop keeps working after the user navigates away from it.
    #[must_use]
    pub fn streaming_message_id(&self) -> Option<MessageId> {
        let tree = self.active_tree.as_ref()?;
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        let is_in_progress = |message_id: MessageId| {
            tree.get(message_id)
                .is_some_and(|msg| msg.status.is_in_progress())
        };
        // Check the active leaf first (also catches in-place status mutations on the tail
        // without rebuilding the cache), then the tracked active-path streaming message,
        // then any generating message on another branch — all in O(1) time.
        if let Some(last) = cache.nodes.last()
            && is_in_progress(last.message_id)
        {
            return Some(last.message_id);
        }
        cache
            .active_streaming_message_id
            .filter(|&id| is_in_progress(id))
            .or_else(|| cache.generating_message_id.filter(|&id| is_in_progress(id)))
    }

    /// Returns the reply generating on a branch other than the viewed one, with the active-path
    /// row whose `< 2/3 >` sibling group leads to it.
    #[must_use]
    pub fn generating_branch(&self) -> Option<(usize, &Message)> {
        let tree = self.active_tree.as_ref()?;
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        let row = cache.generating_branch_row?;
        let msg = tree.get(cache.generating_message_id?)?;
        msg.status.is_in_progress().then_some((row, msg))
    }

    /// Returns `(conversation_id, message_id, tool_call_id)` for the first pending
    /// tool approval along the active branch, matching the primary approval card in
    /// the chat thread.
    #[must_use]
    pub fn first_pending_tool_call(&self) -> Option<(ConversationId, MessageId, ToolCallId)> {
        let conv_id = self.active_tree.as_ref()?.conversation().id;
        self.ensure_active_path_cache();
        self.active_path_cache
            .borrow()
            .first_pending_tool_call
            .map(|(msg_id, tc_id)| (conv_id, msg_id, tc_id))
    }

    /// Returns `true` when an interactive pending tool-approval card is active in Chat
    /// mode and not obscured by a modal overlay.
    #[must_use]
    pub fn has_active_pending_approval(&self) -> bool {
        !self.standalone_quick_ask
            && !self.quick_ask_open
            && self.mode == AppMode::Chat
            && !self.command_palette_open
            && !self.global_search_open
            && !self.keyboard_cheatsheet_open
            && self.pending_delete.is_none()
            && self.folder_ui.editor.is_none()
            && !self.notification_history_open
            && self.model_picker_target.is_none()
            && self.first_pending_tool_call().is_some()
    }

    /// Allocates a request ID for a conversation create and makes it this window's latest
    /// navigation, superseding any earlier create or selection still in flight.
    pub fn begin_create_conversation(&mut self) -> u64 {
        let request_id = next_create_conversation_request_id();
        self.pending_create_request_id = Some(request_id);
        self.pending_conversation_id = None;
        self.accept_initial_conversation = false;
        request_id
    }

    pub(super) fn take_pending_send(&mut self, request_id: Option<u64>) -> Option<PendingSend> {
        let index = self
            .pending_sends
            .iter()
            .position(|pending| Some(pending.request_id) == request_id)?;
        Some(self.pending_sends.remove(index))
    }

    /// Whether a create event without a request ID may act on this window.
    pub(super) fn accepts_uncorrelated_create(&self, request_id: Option<u64>) -> bool {
        request_id.is_none()
            && !self.multi_window_scoped
            && self.pending_create_request_id.is_none()
            && self.pending_sends.is_empty()
    }

    /// Records a token-rate sample for the live streaming sparkline (max 40 samples).
    pub fn push_token_rate_sample(&mut self, tps: f32) {
        if self.token_rate_samples.len() >= 40 {
            self.token_rate_samples.remove(0);
        }
        self.token_rate_samples.push(tps.max(0.0));
    }

    /// Whether a command that names an existing message must wait because a deletion in the open
    /// conversation is still running. Tells the user why when it must.
    ///
    /// Ordinary messages need no hold: the engine queues them behind the deletion and adds them
    /// to whatever branch is active then.
    pub fn hold_send_during_deletion(&mut self) -> bool {
        let deleting = self.active_conversation_id().is_some_and(|active| {
            self.deleting_messages
                .iter()
                .any(|(conversation_id, _)| *conversation_id == active)
        });
        if deleting {
            self.push_notification(
                NotificationLevel::Info,
                "Message not sent",
                "A message in this chat is still being deleted. Try again in a moment.",
            );
        }
        deleting
    }

    /// Latest finished response with text on the active branch.
    #[must_use]
    pub fn last_readable_response(&self) -> Option<MessageId> {
        let tree = self.active_tree.as_ref()?;
        (0..self.active_message_count())
            .rev()
            .filter_map(|row| self.active_path_node(row))
            .filter_map(|node| tree.get(node.message_id))
            .find(|message| {
                message.role == Role::Assistant
                    && message.status != MessageStatus::Streaming
                    && !message.content.trim().is_empty()
            })
            .map(|message| message.id)
    }
}
