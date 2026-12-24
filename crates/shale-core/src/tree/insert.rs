//! Builds a tree and adds messages to it.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};

use crate::branch_choice::{before_active_leaf_moves, before_message_is_added};
use crate::error::{CoreError, CoreResult};
use crate::ids::MessageId;

use super::ConversationTree;
use super::conversation::Conversation;
use super::fast_ids::{FastIdBuildHasher, IdMap};
use super::message::Message;

/// Returns `proposed`, or one microsecond after `latest` if `proposed` is not later.
///
/// Compares whole microseconds because that is the precision storage keeps: two
/// timestamps that differ only below it would become a tie after a reload.
pub(super) fn stamp_after(proposed: DateTime<Utc>, latest: Option<DateTime<Utc>>) -> DateTime<Utc> {
    match latest.map(|at| at.timestamp_micros()) {
        Some(latest) if proposed.timestamp_micros() <= latest => {
            DateTime::from_timestamp_micros(latest.saturating_add(1)).unwrap_or(proposed)
        }
        _ => proposed,
    }
}

impl ConversationTree {
    /// Reconstructs a validated [`ConversationTree`] from a flat message list in
    /// `O(N + sum(k_i log k_i))` time (`O(N log N)` worst-case when sorting sibling groups).
    pub fn from_messages(conversation: Conversation, messages: Vec<Message>) -> CoreResult<Self> {
        let count = messages.len();
        let mut msg_map: IdMap<MessageId, Message> =
            HashMap::with_capacity_and_hasher(count, FastIdBuildHasher::default());
        let mut children: IdMap<Option<MessageId>, Vec<MessageId>> =
            HashMap::with_capacity_and_hasher(count.min(1) + count, FastIdBuildHasher::default());
        let mut latest: Option<(DateTime<Utc>, MessageId)> = None;

        for msg in messages {
            if msg.conversation_id != conversation.id {
                return Err(CoreError::ConversationMismatch {
                    message_id: msg.id,
                    expected: conversation.id,
                    actual: msg.conversation_id,
                });
            }
            let id = msg.id;
            let parent_id = msg.parent_id;
            let created_at = msg.created_at;

            if msg_map.insert(id, msg).is_some() {
                return Err(CoreError::InvalidBranchTarget {
                    message_id: id,
                    reason: "duplicate message id in conversation message list".into(),
                });
            }
            children
                .entry(parent_id)
                .or_insert_with(|| Vec::with_capacity(1))
                .push(id);
            if latest.is_none_or(|(ts, lid)| (created_at, id) > (ts, lid)) {
                latest = Some((created_at, id));
            }
        }

        // O(N) reachability check from all roots (`parent_id == None`). Because every
        // node has at most one parent and duplicate IDs were rejected above, all nodes
        // are reachable from roots iff every parent exists and the graph is acyclic.
        let mut visited = 0usize;
        if let Some(roots) = children.get(&None) {
            let mut stack: Vec<MessageId> = Vec::with_capacity(roots.len());
            stack.extend_from_slice(roots);
            while let Some(id) = stack.pop() {
                visited += 1;
                if let Some(kids) = children.get(&Some(id)) {
                    stack.extend_from_slice(kids);
                }
            }
        }

        if visited != msg_map.len() {
            // Distinguish missing parent references from cycles using an O(N)
            // iterative 3-state (Unvisited / Visiting / Verified) memoized walk.
            for msg in msg_map.values() {
                if let Some(parent_id) = msg.parent_id
                    && !msg_map.contains_key(&parent_id)
                {
                    return Err(CoreError::ParentNotFound(parent_id));
                }
            }

            #[derive(Clone, Copy, PartialEq, Eq)]
            enum VisitState {
                Visiting,
                Verified,
            }

            let mut visit_state: IdMap<MessageId, VisitState> =
                HashMap::with_capacity_and_hasher(msg_map.len(), FastIdBuildHasher::default());
            let mut path_buf: Vec<MessageId> = Vec::new();
            for &start_id in msg_map.keys() {
                if visit_state.get(&start_id) == Some(&VisitState::Verified) {
                    continue;
                }
                path_buf.clear();
                let mut cursor = Some(start_id);
                while let Some(id) = cursor {
                    match visit_state.get(&id) {
                        Some(VisitState::Verified) => break,
                        Some(VisitState::Visiting) => return Err(CoreError::CycleDetected(id)),
                        None => {
                            let msg = msg_map.get(&id).ok_or(CoreError::ParentNotFound(id))?;
                            visit_state.insert(id, VisitState::Visiting);
                            path_buf.push(id);
                            cursor = msg.parent_id;
                        }
                    }
                }
                for &id in &path_buf {
                    visit_state.insert(id, VisitState::Verified);
                }
            }
        }

        let mut has_branches = false;
        for sibs in children.values_mut() {
            if sibs.len() > 1 {
                has_branches = true;
                sibs.sort_by(|a, b| {
                    let ma = &msg_map[a];
                    let mb = &msg_map[b];
                    ma.created_at.cmp(&mb.created_at).then_with(|| a.cmp(b))
                });
            }
        }

        let mut conv = conversation;
        // Validate or infer active_leaf.
        if let Some(leaf) = conv.active_leaf
            && !msg_map.contains_key(&leaf)
        {
            conv.active_leaf = None;
        }
        if conv.active_leaf.is_none() {
            conv.active_leaf = latest.map(|(_, id)| id);
        }

        let mut tree = Self {
            conversation: conv,
            messages: msg_map,
            children,
            preferred_child: IdMap::default(),
            ratings: IdMap::default(),
        };

        if has_branches && let Some(leaf) = tree.conversation.active_leaf {
            let Ok(()) = before_active_leaf_moves(&mut tree, None, Some(leaf));
        }

        Ok(tree)
    }

    /// Inserts a message into the tree, updating sibling order, preferred path,
    /// and setting it as the conversation's `active_leaf`.
    ///
    /// `created_at` is trusted, so siblings sort the same way as in
    /// [`from_messages`](Self::from_messages). Use this for messages that already
    /// have a place in history, and [`insert_new_message`](Self::insert_new_message)
    /// for messages that are being written now.
    pub fn insert_message(&mut self, message: Message) -> CoreResult<MessageId> {
        let id = self.attach_message(message)?;
        self.activate(Some(id));
        Ok(id)
    }

    /// Inserts `messages` (parents before children) as extra branches, leaving the
    /// active leaf and the branch that every existing fork opens as they are.
    ///
    /// Stops at the first invalid message; those before it stay in the tree.
    pub fn insert_inactive_messages(&mut self, messages: Vec<Message>) -> CoreResult<()> {
        for parent in messages.iter().filter_map(|m| m.parent_id) {
            let Ok(()) = before_message_is_added(self, parent);
        }
        for message in messages {
            self.attach_message(message)?;
        }
        Ok(())
    }

    /// Validates and indexes a message without touching the active leaf or any choice.
    fn attach_message(&mut self, message: Message) -> CoreResult<MessageId> {
        if message.conversation_id != self.conversation.id {
            return Err(CoreError::ConversationMismatch {
                message_id: message.id,
                expected: self.conversation.id,
                actual: message.conversation_id,
            });
        }
        if self.messages.contains_key(&message.id) {
            return Err(CoreError::InvalidBranchTarget {
                message_id: message.id,
                reason: "duplicate message id already exists in conversation tree".into(),
            });
        }
        if let Some(parent_id) = message.parent_id {
            if parent_id == message.id {
                return Err(CoreError::CycleDetected(message.id));
            }
            if !self.messages.contains_key(&parent_id) {
                return Err(CoreError::ParentNotFound(parent_id));
            }
        }

        let id = message.id;
        let parent_id = message.parent_id;
        let created_at = message.created_at;

        self.messages.insert(id, message);
        let sibs = self
            .children
            .entry(parent_id)
            .or_insert_with(|| Vec::with_capacity(1));
        let is_ordered_append = sibs
            .last()
            .and_then(|last_id| self.messages.get(last_id))
            .is_none_or(|last_msg| (last_msg.created_at, last_msg.id) <= (created_at, id));
        if is_ordered_append {
            sibs.push(id);
        } else {
            let pos = sibs.partition_point(|sid| {
                self.messages
                    .get(sid)
                    .is_some_and(|m| (m.created_at, m.id) < (created_at, id))
            });
            sibs.insert(pos, id);
        }
        if created_at > self.conversation.updated_at {
            self.conversation.updated_at = created_at;
        }
        Ok(id)
    }

    /// Creation time for a message that is written now, as [`Self::insert_new_message`] chooses
    /// it: later than every message already in the conversation.
    #[must_use]
    pub fn next_message_time(&self) -> DateTime<Utc> {
        stamp_after(
            Utc::now(),
            self.messages.values().map(|m| m.created_at).max(),
        )
    }

    /// Inserts a message that is being written now, and returns it as stored in the tree.
    ///
    /// Sibling order and the sidebar preview both derive from `created_at`, but the
    /// system clock can move backwards (a corrected clock, dual boot, a bad NTP
    /// source). If `created_at` is not later than every message already in the
    /// conversation, it is moved to just after the latest one, so the newest message
    /// always sorts last. Callers must persist the returned message, not the one they
    /// passed in, or the order would change on reload.
    ///
    /// `updated_at` keeps the unadjusted time: it ranks this conversation against
    /// others, so an old message stamped in the future must not hold it at the top. The
    /// store knows those others and may choose a later time, which the caller takes over.
    ///
    /// Reads every message of the conversation to find the latest one: `O(N)`.
    pub fn insert_new_message(&mut self, mut message: Message) -> CoreResult<Message> {
        let written_at = message.created_at;
        let latest = self.messages.values().map(|m| m.created_at).max();
        message.created_at = stamp_after(written_at, latest);
        self.insert_message(message.clone())?;
        self.conversation.updated_at = written_at;
        Ok(message)
    }

    /// Moves timestamps later than `now` back to `now` or just before it, keeping the
    /// relative order of all messages.
    ///
    /// For imported conversations, whose timestamps come from another machine's clock.
    /// Without this, every later message would have to be stamped in the future too.
    pub fn clamp_future_timestamps(&mut self, now: DateTime<Utc>) {
        self.conversation.created_at = self.conversation.created_at.min(now);
        self.conversation.updated_at = self.conversation.updated_at.min(now);

        let mut newest_first: Vec<(DateTime<Utc>, MessageId)> = self
            .messages
            .values()
            .map(|m| (m.created_at, m.id))
            .collect();
        newest_first.sort_unstable_by(|a, b| b.cmp(a));

        let mut ceiling = now;
        for (created_at, id) in newest_first {
            // Everything after this in the list is older still.
            if created_at <= ceiling {
                break;
            }
            if let Some(message) = self.messages.get_mut(&id) {
                message.created_at = ceiling;
            }
            ceiling -= Duration::microseconds(1);
        }
    }

    /// Inserts `messages` (parents before children) as extra branches, then activates the branch
    /// through `activate`.
    ///
    /// With `activate` set to `None` the active leaf and the remembered branch at every affected
    /// parent stay as they were, unlike with [`insert_message`](Self::insert_message).
    pub fn insert_branches(
        &mut self,
        messages: Vec<Message>,
        activate: Option<MessageId>,
    ) -> CoreResult<()> {
        self.insert_inactive_messages(messages)?;
        if let Some(target) = activate {
            self.switch_to_branch(target)?;
        }
        Ok(())
    }
}
