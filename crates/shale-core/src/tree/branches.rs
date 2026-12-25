//! The open branch, switching and forking branches, and removing them.

use std::collections::HashMap;
use std::convert::Infallible;

use chrono::{DateTime, Utc};

use crate::branch_choice::BranchChoices;
use crate::error::{CoreError, CoreResult};
use crate::ids::MessageId;
use crate::outside_text::{EXTERNAL_PROMPT_LABEL, TextOrigin};

use super::attachment::Attachment;
use super::conversation::Conversation;
use super::fast_ids::{FastIdBuildHasher, IdMap, IdSet};
use super::insert::stamp_after;
use super::message::{Message, MessageStatus};
use super::{BranchMapRow, ConversationTree, SubtreeNode};

impl ConversationTree {
    /// Iterates over the remembered `(parent, child)` choice at every fork the user
    /// has visited, in unspecified order.
    ///
    /// [`Self::from_messages`] can only infer the choices on the active path, so
    /// persistence layers save these and hand them back to
    /// [`Self::restore_branch_choices`] after a rebuild.
    pub fn branch_choices(&self) -> impl Iterator<Item = (MessageId, MessageId)> + '_ {
        self.preferred_child
            .iter()
            .map(|(&parent, &child)| (parent, child))
    }

    /// Restores choices saved from [`Self::branch_choices`] in `O(choices)` time.
    ///
    /// Choices already known to this tree win, so the active path is never
    /// contradicted. Pairs that do not name a parent and its direct child are ignored:
    /// a stale navigation hint must not make a conversation unloadable.
    pub fn restore_branch_choices(
        &mut self,
        choices: impl IntoIterator<Item = (MessageId, MessageId)>,
    ) {
        for (parent, child) in choices {
            if self
                .messages
                .get(&child)
                .is_some_and(|m| m.parent_id == Some(parent))
            {
                self.preferred_child.entry(parent).or_insert(child);
            }
        }
    }

    /// Computes the ordered root-to-`leaf` message path in `O(depth)` time.
    ///
    /// Returns an empty vector if `leaf` does not exist in the tree.
    #[must_use]
    pub fn active_path(&self, leaf: MessageId) -> Vec<&Message> {
        if !self.messages.contains_key(&leaf) {
            return Vec::new();
        }
        let total = self.messages.len();
        // Estimate depth without over-allocating on wide bushy trees while avoiding
        // repeated reallocations on deep linear chains.
        let initial_cap = if self.children.len() >= total.saturating_mul(3) / 4 {
            total
        } else {
            total.min(64)
        };
        let mut path = Vec::with_capacity(initial_cap);
        let mut cursor = Some(leaf);
        while let Some(id) = cursor {
            if path.len() >= total {
                break;
            }
            let Some(msg) = self.messages.get(&id) else {
                break;
            };
            path.push(msg);
            cursor = msg.parent_id;
        }
        path.reverse();
        path
    }

    /// Convenience helper returning [`active_path`](Self::active_path) for the
    /// conversation's current `active_leaf`.
    #[must_use]
    pub fn current_active_path(&self) -> Vec<&Message> {
        self.conversation
            .active_leaf
            .map(|leaf| self.active_path(leaf))
            .unwrap_or_default()
    }

    /// Zero-allocation sibling lookup returning `(zero_based_index, total_siblings, ordered_slice)`.
    ///
    /// Returns `(0, 0, &[])` if `msg_id` is not present in the tree.
    #[must_use]
    pub fn sibling_slice(&self, msg_id: MessageId) -> (usize, usize, &[MessageId]) {
        let Some(msg) = self.messages.get(&msg_id) else {
            return (0, 0, &[]);
        };
        let Some(list) = self.children.get(&msg.parent_id) else {
            return (0, 0, &[]);
        };
        let idx = list.iter().position(|&id| id == msg_id).unwrap_or(0);
        (idx, list.len(), list.as_slice())
    }

    /// Returns `(zero_based_index, total_siblings, ordered_sibling_ids)` for `msg_id`.
    ///
    /// Used by branch navigation controls (e.g. `< 2/3 >` renders `index + 1` of `total`).
    /// Returns `(0, 0, Vec::new())` if `msg_id` is not present in the tree.
    #[must_use]
    pub fn siblings(&self, msg_id: MessageId) -> (usize, usize, Vec<MessageId>) {
        let (idx, total, slice) = self.sibling_slice(msg_id);
        let mut owned = Vec::with_capacity(slice.len());
        owned.extend_from_slice(slice);
        (idx, total, owned)
    }

    /// Non-destructively edits `target_id` by creating a new sibling branch sharing
    /// the same parent and role, making the new message the active leaf. `O(N)`, like
    /// [`insert_new_message`](Self::insert_new_message).
    ///
    /// The new text is usually a changed copy of the old one, so the marks of text from
    /// outside stay, also if the edit removes the label of an MCP prompt.
    pub fn edit_and_branch(
        &mut self,
        target_id: MessageId,
        new_content: String,
        attachments: Vec<Attachment>,
    ) -> CoreResult<MessageId> {
        let target = self
            .messages
            .get(&target_id)
            .ok_or(CoreError::MessageNotFound(target_id))?;

        let mut branched = Message {
            id: if target.is_imported() {
                MessageId::new_foreign()
            } else {
                MessageId::new()
            },
            conversation_id: self.conversation.id,
            parent_id: target.parent_id,
            role: target.role,
            content: new_content,
            reasoning: None,
            reasoning_origin: None,
            model_id: target.model_id.clone(),
            provider_id: target.provider_id,
            attachments,
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at: Utc::now(),
            status: MessageStatus::Complete,
            error_kind: None,
            fallback_from_model: None,
            outside_origins: target.outside_origins.clone(),
        };
        if target.content.contains(EXTERNAL_PROMPT_LABEL) {
            branched.add_outside_origin(TextOrigin::McpPrompt);
        }

        Ok(self.insert_new_message(branched)?.id)
    }

    /// Forks a brand-new independent [`ConversationTree`] containing a clean copy of
    /// the path from the root down to and including `pivot_id`.
    ///
    /// Cloned messages have their `usage` and `latency` cleared because those metrics
    /// belong to the original conversation's API calls and must not be double-counted
    /// in cost analytics. Ratings are not copied either, so that each one counts once.
    ///
    /// The copy of an imported chat or message still counts as imported.
    pub fn fork_from(&self, pivot_id: MessageId, new_title: impl Into<String>) -> CoreResult<Self> {
        if !self.messages.contains_key(&pivot_id) {
            return Err(CoreError::MessageNotFound(pivot_id));
        }

        let mut forked_conv = Conversation::new(new_title);
        if self.conversation.id.is_foreign() {
            forked_conv.id = forked_conv.id.to_foreign();
        }
        forked_conv.folder_id = self.conversation.folder_id;
        forked_conv
            .folder_context
            .clone_from(&self.conversation.folder_context);
        forked_conv.preset_id = self.conversation.preset_id;
        forked_conv
            .model_binding
            .clone_from(&self.conversation.model_binding);
        forked_conv
            .model_params
            .clone_from(&self.conversation.model_params);

        let path = self.active_path(pivot_id);
        let cap = path.len();
        let mut forked = Self {
            conversation: forked_conv,
            messages: HashMap::with_capacity_and_hasher(cap, FastIdBuildHasher::default()),
            children: HashMap::with_capacity_and_hasher(
                cap.saturating_add(1),
                FastIdBuildHasher::default(),
            ),
            preferred_child: IdMap::default(),
            ratings: IdMap::default(),
        };

        let forked_at = forked.conversation.updated_at;
        let mut new_parent: Option<MessageId> = None;
        let mut latest: Option<DateTime<Utc>> = None;
        for orig in path {
            let mut cloned = orig.clone();
            cloned.id = if orig.is_imported() {
                MessageId::new_foreign()
            } else {
                MessageId::new()
            };
            cloned.conversation_id = forked.conversation.id;
            cloned.parent_id = new_parent;
            cloned.usage = None;
            cloned.latency = None;
            // The source path may contain a clock jump; keep the copy in path order so
            // that its preview shows the last message.
            cloned.created_at = stamp_after(cloned.created_at, latest);
            latest = Some(cloned.created_at);
            let inserted_id = forked.insert_message(cloned)?;
            new_parent = Some(inserted_id);
        }
        forked.conversation.updated_at = forked_at;

        Ok(forked)
    }

    /// Switches from `msg_id` to a sibling offset by `delta` (e.g. `-1` for previous,
    /// `+1` for next) in `O(siblings + depth)` time, scanning `msg_id`'s sibling group
    /// and descending along preferred descendants to update `active_leaf`.
    pub fn switch_sibling(&mut self, msg_id: MessageId, delta: isize) -> CoreResult<MessageId> {
        if !self.messages.contains_key(&msg_id) {
            return Err(CoreError::MessageNotFound(msg_id));
        }
        let target_id = {
            let (idx, total, sibs) = self.sibling_slice(msg_id);
            if total == 0 {
                return Err(CoreError::InvalidBranchTarget {
                    message_id: msg_id,
                    reason: "message has no sibling list".into(),
                });
            }
            let target_idx = idx
                .checked_add_signed(delta)
                .filter(|&target| target < total)
                .ok_or_else(|| CoreError::InvalidBranchTarget {
                    message_id: msg_id,
                    reason: format!(
                        "sibling offset {delta} from index {idx} out of bounds for {total} siblings"
                    ),
                })?;
            sibs[target_idx]
        };
        self.switch_to_branch(target_id)
    }

    /// Activates the branch passing through `node_id` in `O(depth)` time, updating
    /// ancestor branch preferences and descending to the preferred leaf below `node_id`.
    pub fn switch_to_branch(&mut self, node_id: MessageId) -> CoreResult<MessageId> {
        if !self.messages.contains_key(&node_id) {
            return Err(CoreError::MessageNotFound(node_id));
        }

        // Remember this branch on every ancestor up to root, and the branch being left
        // before the descent below looks up the choices.
        self.activate(Some(node_id));

        // Descend through preferred children (or latest child) until reaching a leaf.
        let mut cursor = node_id;
        let limit = self.messages.len();
        for _ in 0..=limit {
            let Some(kids) = self.children.get(&Some(cursor)) else {
                break;
            };
            let next = if kids.len() == 1 {
                Some(kids[0])
            } else {
                self.preferred_child
                    .get(&cursor)
                    .copied()
                    .filter(|cid| self.messages.contains_key(cid))
                    .or_else(|| kids.last().copied())
            };
            match next {
                Some(child) => cursor = child,
                None => break,
            }
        }

        self.activate(Some(cursor));
        Ok(cursor)
    }

    /// Returns `node_id` followed by every descendant across all branches below it.
    ///
    /// Returns an empty vector if `node_id` does not exist in the tree. Uses an explicit
    /// work list (zero recursion), so arbitrarily deep threads cannot overflow the stack.
    #[must_use]
    pub fn subtree_ids(&self, node_id: MessageId) -> Vec<MessageId> {
        if !self.messages.contains_key(&node_id) {
            return Vec::new();
        }
        let mut ids = vec![node_id];
        let mut next = 0;
        while let Some(&id) = ids.get(next) {
            ids.extend_from_slice(self.children_of(Some(id)));
            next += 1;
        }
        ids
    }

    /// Permanently removes `node_id` and every message below it, returning the removed IDs
    /// (`node_id` first).
    ///
    /// Remaining siblings close the gap, so their indices and counts are renumbered. When the
    /// active leaf was inside the removed subtree, the nearest sibling branch (previous, else
    /// next) becomes active down to its preferred leaf; without siblings the parent becomes the
    /// leaf, and removing the only root leaves an empty conversation. An active leaf outside the
    /// subtree is untouched.
    pub fn remove_subtree(&mut self, node_id: MessageId) -> CoreResult<Vec<MessageId>> {
        let parent_id = self
            .messages
            .get(&node_id)
            .ok_or(CoreError::MessageNotFound(node_id))?
            .parent_id;

        let removed = self.subtree_ids(node_id);
        let mut active_leaf_removed = false;
        for &id in &removed {
            self.messages.remove(&id);
            self.children.remove(&Some(id));
            self.preferred_child.remove(&id);
            self.ratings.remove(&id);
            active_leaf_removed |= self.conversation.active_leaf == Some(id);
        }

        let mut fallback_sibling = None;
        let mut siblings_left = 0;
        if let Some(siblings) = self.children.get_mut(&parent_id) {
            if let Some(index) = siblings.iter().position(|&id| id == node_id) {
                siblings.remove(index);
                fallback_sibling = siblings.get(index.saturating_sub(1)).copied();
            }
            siblings_left = siblings.len();
        }
        if siblings_left == 0 {
            // Childless nodes have no `children` entry anywhere else in the tree.
            self.children.remove(&parent_id);
        }

        // An inactive parent may still remember the removed branch as its last visited child.
        if let Some(parent) = parent_id
            && self.preferred_child.get(&parent) == Some(&node_id)
        {
            match fallback_sibling {
                Some(sibling) if siblings_left > 1 => {
                    self.preferred_child.insert(parent, sibling);
                }
                _ => {
                    self.preferred_child.remove(&parent);
                }
            }
        }

        if active_leaf_removed {
            self.conversation.active_leaf = None;
            if let Some(next) = fallback_sibling.or(parent_id) {
                self.switch_to_branch(next)?;
            }
        }
        Ok(removed)
    }

    /// Walks the whole tree in pre-order and returns one topology-only row per message.
    ///
    /// Uses an explicit heap-allocated stack (zero recursion), so trees of arbitrary
    /// depth (10,000+ messages) are traversed safely without risking call-stack overflow.
    #[must_use]
    pub fn branch_map_rows(&self) -> Vec<BranchMapRow> {
        let total = self.messages.len();
        if total == 0 {
            return Vec::new();
        }

        let active_leaf = self.conversation.active_leaf;
        let mut active_set: IdSet<MessageId> = IdSet::default();
        if let Some(leaf) = active_leaf {
            let mut cursor = Some(leaf);
            while let Some(id) = cursor {
                if active_set.len() >= total || !active_set.insert(id) {
                    break;
                }
                cursor = self.messages.get(&id).and_then(|m| m.parent_id);
            }
        }

        struct Frame {
            message_id: MessageId,
            depth: usize,
            sibling_index: usize,
            sibling_count: usize,
        }

        let roots = self.children_of(None);
        let mut stack: Vec<Frame> = Vec::with_capacity(roots.len().max(16));
        let root_count = roots.len();
        for (sibling_index, &message_id) in roots.iter().enumerate().rev() {
            stack.push(Frame {
                message_id,
                depth: 0,
                sibling_index,
                sibling_count: root_count,
            });
        }

        let mut out = Vec::with_capacity(total);
        while let Some(frame) = stack.pop() {
            if out.len() >= total {
                break;
            }
            if !self.messages.contains_key(&frame.message_id) {
                continue;
            }
            let kids = self.children_of(Some(frame.message_id));
            let kid_count = kids.len();
            if kid_count > 0 {
                let next_depth = frame.depth.saturating_add(1);
                for (sibling_index, &child_id) in kids.iter().enumerate().rev() {
                    stack.push(Frame {
                        message_id: child_id,
                        depth: next_depth,
                        sibling_index,
                        sibling_count: kid_count,
                    });
                }
            }
            out.push(BranchMapRow {
                message_id: frame.message_id,
                depth: frame.depth,
                sibling_index: frame.sibling_index,
                sibling_count: frame.sibling_count,
                is_on_active_path: active_set.contains(&frame.message_id),
                is_active_leaf: active_leaf == Some(frame.message_id),
            });
        }
        out
    }

    /// Generates a pre-order flattened branch tree map with message previews and metadata.
    ///
    /// Same rows and order as [`Self::branch_map_rows`], with owned text per message.
    #[must_use]
    pub fn subtree_map(&self) -> Vec<SubtreeNode> {
        self.branch_map_rows()
            .into_iter()
            .filter_map(|row| {
                let msg = self.messages.get(&row.message_id)?;
                Some(SubtreeNode {
                    message_id: row.message_id,
                    parent_id: msg.parent_id,
                    role: msg.role,
                    preview: msg.preview_line(64),
                    depth: row.depth,
                    sibling_index: row.sibling_index,
                    sibling_count: row.sibling_count,
                    is_on_active_path: row.is_on_active_path,
                    is_active_leaf: row.is_active_leaf,
                    model_id: msg.model_id.clone(),
                    status: msg.status.clone(),
                    children: self.children_of(Some(row.message_id)).to_vec(),
                })
            })
            .collect()
    }
}

/// Lookups in a tree cannot fail.
impl BranchChoices for ConversationTree {
    type Error = Infallible;

    fn parent_of(&self, id: MessageId) -> Result<Option<MessageId>, Infallible> {
        Ok(self.messages.get(&id).and_then(|m| m.parent_id))
    }

    fn has_other_child(&self, parent: MessageId, child: MessageId) -> Result<bool, Infallible> {
        Ok(self.children_of(Some(parent)).iter().any(|&id| id != child))
    }

    fn newest_child(&self, parent: MessageId) -> Result<Option<MessageId>, Infallible> {
        Ok(self.children_of(Some(parent)).last().copied())
    }

    fn recorded_choice(&self, parent: MessageId) -> Result<Option<MessageId>, Infallible> {
        Ok(self.preferred_child.get(&parent).copied())
    }

    fn record_choice(&mut self, parent: MessageId, child: MessageId) -> Result<(), Infallible> {
        self.preferred_child.insert(parent, child);
        Ok(())
    }
}
