//! Conversation tree and branching data structures.
//!
//! Messages inside a conversation form a rooted forest/tree connected by
//! `parent_id` links. Editing or regenerating any message creates a new sibling
//! branch without destroying earlier branches, and switching branches is
//! `O(depth)`.

use std::collections::{HashMap, HashSet};
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};
use crate::ids::{AttachmentId, ConversationId, FolderId, MessageId, PresetId};
use crate::mcp::ToolCallRecord;
use crate::provider::{ProviderKind, ResponseLatency, TokenUsage};

/// Author role of a message in a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::System => f.write_str("system"),
            Self::User => f.write_str("user"),
            Self::Assistant => f.write_str("assistant"),
            Self::Tool => f.write_str("tool"),
        }
    }
}

/// Kind of attachment associated with a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    File,
    TextSnippet,
}

/// File, image, or text snippet attached to a message.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: AttachmentId,
    pub name: String,
    pub mime_type: String,
    pub kind: AttachmentKind,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
}

impl fmt::Debug for Attachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let data_summary = self
            .data_base64
            .as_ref()
            .map(|s| format!("<base64 {} bytes>", s.len()));
        f.debug_struct("Attachment")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("mime_type", &self.mime_type)
            .field("kind", &self.kind)
            .field("size_bytes", &self.size_bytes)
            .field("path", &self.path)
            .field("data_base64", &data_summary)
            .finish()
    }
}

/// Lifecycle state of a message node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MessageStatus {
    Pending,
    Streaming,
    Complete,
    Cancelled,
    Error(String),
}

impl MessageStatus {
    /// Returns `true` if the message is still actively generating.
    #[must_use]
    pub const fn is_in_progress(&self) -> bool {
        matches!(self, Self::Pending | Self::Streaming)
    }
}

/// Sidebar folder for organizing conversations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub id: FolderId,
    pub name: String,
    pub sort_order: i32,
}

impl Folder {
    /// Creates a new folder with the given name and sort order.
    #[must_use]
    pub fn new(name: impl Into<String>, sort_order: i32) -> Self {
        Self {
            id: FolderId::new(),
            name: name.into(),
            sort_order,
        }
    }
}

/// Metadata header for a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    pub id: ConversationId,
    pub title: String,
    pub folder_id: Option<FolderId>,
    pub pinned: bool,
    pub preset_id: Option<PresetId>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub active_leaf: Option<MessageId>,
}

impl Conversation {
    /// Creates a new empty conversation.
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        let now = Utc::now();
        Self {
            id: ConversationId::new(),
            title: title.into(),
            folder_id: None,
            pinned: false,
            preset_id: None,
            created_at: now,
            updated_at: now,
            active_leaf: None,
        }
    }
}

/// A single message node within a [`ConversationTree`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub conversation_id: ConversationId,
    pub parent_id: Option<MessageId>,
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<ProviderKind>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency: Option<ResponseLatency>,
    pub created_at: DateTime<Utc>,
    pub status: MessageStatus,
}

impl Message {
    /// Creates a completed user message.
    #[must_use]
    pub fn user(
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: MessageId::new(),
            conversation_id,
            parent_id,
            role: Role::User,
            content: content.into(),
            reasoning: None,
            model_id: None,
            provider_id: None,
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            usage: None,
            latency: None,
            created_at: Utc::now(),
            status: MessageStatus::Complete,
        }
    }

    /// Creates an assistant message (typically starting as [`MessageStatus::Pending`] or [`MessageStatus::Streaming`]).
    #[must_use]
    pub fn assistant(
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        provider_id: ProviderKind,
        model_id: impl Into<String>,
        content: impl Into<String>,
        status: MessageStatus,
    ) -> Self {
        Self {
            id: MessageId::new(),
            conversation_id,
            parent_id,
            role: Role::Assistant,
            content: content.into(),
            reasoning: None,
            model_id: Some(model_id.into()),
            provider_id: Some(provider_id),
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            usage: None,
            latency: None,
            created_at: Utc::now(),
            status,
        }
    }

    /// Creates a system prompt message.
    #[must_use]
    pub fn system(
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: MessageId::new(),
            conversation_id,
            parent_id,
            role: Role::System,
            content: content.into(),
            reasoning: None,
            model_id: None,
            provider_id: None,
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            usage: None,
            latency: None,
            created_at: Utc::now(),
            status: MessageStatus::Complete,
        }
    }

    /// Creates a tool result message.
    #[must_use]
    pub fn tool(
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: MessageId::new(),
            conversation_id,
            parent_id,
            role: Role::Tool,
            content: content.into(),
            reasoning: None,
            model_id: None,
            provider_id: None,
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            usage: None,
            latency: None,
            created_at: Utc::now(),
            status: MessageStatus::Complete,
        }
    }
}

/// Flattened visual node describing a message in the inspector branch tree map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtreeNode {
    pub message_id: MessageId,
    pub parent_id: Option<MessageId>,
    pub role: Role,
    pub preview: String,
    pub depth: usize,
    pub sibling_index: usize,
    pub sibling_count: usize,
    pub is_on_active_path: bool,
    pub is_active_leaf: bool,
    pub model_id: Option<String>,
    pub status: MessageStatus,
    pub children: Vec<MessageId>,
}

/// In-memory indexed tree of all messages belonging to a [`Conversation`].
///
/// Supports `O(depth)` active path resolution, sibling lookup, non-destructive
/// edit-and-branch, full conversation forking, and branch map generation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationTree {
    conversation: Conversation,
    messages: HashMap<MessageId, Message>,
    children: HashMap<Option<MessageId>, Vec<MessageId>>,
    preferred_child: HashMap<MessageId, MessageId>,
}

impl ConversationTree {
    /// Creates an empty tree for `conversation`.
    #[must_use]
    pub fn new(conversation: Conversation) -> Self {
        Self {
            conversation,
            messages: HashMap::new(),
            children: HashMap::new(),
            preferred_child: HashMap::new(),
        }
    }

    /// Reconstructs a validated [`ConversationTree`] from a flat message list in `O(N)` time.
    pub fn from_messages(conversation: Conversation, messages: Vec<Message>) -> CoreResult<Self> {
        let count = messages.len();
        let mut msg_map: HashMap<MessageId, Message> = HashMap::with_capacity(count);
        let mut children: HashMap<Option<MessageId>, Vec<MessageId>> =
            HashMap::with_capacity(count.min(1) + count);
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
            children.entry(parent_id).or_default().push(id);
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

            let mut visit_state: HashMap<MessageId, VisitState> =
                HashMap::with_capacity(msg_map.len());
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

        for sibs in children.values_mut() {
            if sibs.len() > 1 {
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
            preferred_child: HashMap::with_capacity(count),
        };

        if let Some(leaf) = tree.conversation.active_leaf {
            tree.record_preferred_ancestry(leaf);
        }

        Ok(tree)
    }

    /// Returns the conversation metadata header.
    #[must_use]
    pub const fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// Returns a mutable reference to the conversation metadata header.
    pub fn conversation_mut(&mut self) -> &mut Conversation {
        &mut self.conversation
    }

    /// Total number of messages across all branches in this conversation.
    #[must_use]
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Returns `true` if the conversation contains no messages.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Looks up a message by ID.
    #[must_use]
    pub fn get(&self, id: MessageId) -> Option<&Message> {
        self.messages.get(&id)
    }

    /// Looks up a mutable message by ID.
    pub fn get_mut(&mut self, id: MessageId) -> Option<&mut Message> {
        self.messages.get_mut(&id)
    }

    /// Iterates over all messages across all branches in arbitrary order.
    pub fn all_messages(&self) -> impl Iterator<Item = &Message> {
        self.messages.values()
    }

    /// Returns ordered direct children of `parent_id` (`None` for root messages).
    #[must_use]
    pub fn children_of(&self, parent_id: Option<MessageId>) -> &[MessageId] {
        self.children.get(&parent_id).map_or(&[], Vec::as_slice)
    }

    /// Inserts a message into the tree, updating sibling order, preferred path,
    /// and setting it as the conversation's `active_leaf`.
    pub fn insert_message(&mut self, message: Message) -> CoreResult<MessageId> {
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
        self.children.entry(parent_id).or_default().push(id);
        self.record_preferred_ancestry(id);
        self.conversation.active_leaf = Some(id);
        if created_at > self.conversation.updated_at {
            self.conversation.updated_at = created_at;
        }
        Ok(id)
    }

    /// Computes the ordered root-to-`leaf` message path in `O(depth)` time.
    ///
    /// Returns an empty vector if `leaf` does not exist in the tree.
    #[must_use]
    pub fn active_path(&self, leaf: MessageId) -> Vec<&Message> {
        if !self.messages.contains_key(&leaf) {
            return Vec::new();
        }
        let mut path = Vec::new();
        let mut cursor = Some(leaf);
        let limit = self.messages.len();
        while let Some(id) = cursor {
            if path.len() > limit {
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

    /// Returns `(zero_based_index, total_siblings, ordered_sibling_ids)` for `msg_id`.
    ///
    /// Used by branch navigation controls (e.g. `< 2/3 >` renders `index + 1` of `total`).
    /// Returns `(0, 0, Vec::new())` if `msg_id` is not present in the tree.
    #[must_use]
    pub fn siblings(&self, msg_id: MessageId) -> (usize, usize, Vec<MessageId>) {
        let Some(msg) = self.messages.get(&msg_id) else {
            return (0, 0, Vec::new());
        };
        let Some(list) = self.children.get(&msg.parent_id) else {
            return (0, 0, Vec::new());
        };
        let idx = list.iter().position(|&id| id == msg_id).unwrap_or(0);
        (idx, list.len(), list.clone())
    }

    /// Non-destructively edits `target_id` by creating a new sibling branch sharing
    /// the same parent and role, making the new message the active leaf.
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

        let branched = Message {
            id: MessageId::new(),
            conversation_id: self.conversation.id,
            parent_id: target.parent_id,
            role: target.role,
            content: new_content,
            reasoning: None,
            model_id: target.model_id.clone(),
            provider_id: target.provider_id,
            attachments,
            tool_calls: Vec::new(),
            usage: None,
            latency: None,
            created_at: Utc::now(),
            status: MessageStatus::Complete,
        };

        self.insert_message(branched)
    }

    /// Forks a brand-new independent [`ConversationTree`] containing a clean copy of
    /// the path from the root down to and including `pivot_id`.
    pub fn fork_from(&self, pivot_id: MessageId, new_title: impl Into<String>) -> CoreResult<Self> {
        if !self.messages.contains_key(&pivot_id) {
            return Err(CoreError::MessageNotFound(pivot_id));
        }

        let mut forked_conv = Conversation::new(new_title);
        forked_conv.folder_id = self.conversation.folder_id;
        forked_conv.preset_id = self.conversation.preset_id;

        let mut forked = Self::new(forked_conv);
        let path = self.active_path(pivot_id);

        let mut new_parent: Option<MessageId> = None;
        for orig in path {
            let mut cloned = orig.clone();
            cloned.id = MessageId::new();
            cloned.conversation_id = forked.conversation.id;
            cloned.parent_id = new_parent;
            let inserted_id = forked.insert_message(cloned)?;
            new_parent = Some(inserted_id);
        }

        Ok(forked)
    }

    /// Switches from `msg_id` to a sibling offset by `delta` (e.g. `-1` for previous,
    /// `+1` for next) in `O(depth)` time, descending along preferred descendants to
    /// update `active_leaf`.
    pub fn switch_sibling(&mut self, msg_id: MessageId, delta: isize) -> CoreResult<MessageId> {
        if !self.messages.contains_key(&msg_id) {
            return Err(CoreError::MessageNotFound(msg_id));
        }
        let (idx, total, sibs) = self.siblings(msg_id);
        if total == 0 {
            return Err(CoreError::InvalidBranchTarget {
                message_id: msg_id,
                reason: "message has no sibling list".into(),
            });
        }
        let target_idx = idx as isize + delta;
        if target_idx < 0 || target_idx >= total as isize {
            return Err(CoreError::InvalidBranchTarget {
                message_id: msg_id,
                reason: format!(
                    "sibling offset {delta} from index {idx} out of bounds for {total} siblings"
                ),
            });
        }
        let target_id = sibs[target_idx as usize];
        self.switch_to_branch(target_id)
    }

    /// Activates the branch passing through `node_id` in `O(depth)` time, updating
    /// ancestor branch preferences and descending to the preferred leaf below `node_id`.
    pub fn switch_to_branch(&mut self, node_id: MessageId) -> CoreResult<MessageId> {
        if !self.messages.contains_key(&node_id) {
            return Err(CoreError::MessageNotFound(node_id));
        }

        // Remember this branch on every ancestor up to root.
        self.record_preferred_ancestry(node_id);

        // Descend through preferred children (or latest child) until reaching a leaf.
        let mut cursor = node_id;
        let limit = self.messages.len();
        for _ in 0..=limit {
            let next = self
                .preferred_child
                .get(&cursor)
                .copied()
                .filter(|cid| self.messages.contains_key(cid))
                .or_else(|| {
                    self.children
                        .get(&Some(cursor))
                        .and_then(|kids| kids.last().copied())
                });
            match next {
                Some(child) => cursor = child,
                None => break,
            }
        }

        self.conversation.active_leaf = Some(cursor);
        Ok(cursor)
    }

    /// Generates a pre-order flattened branch tree map for the right inspector panel.
    #[must_use]
    pub fn subtree_map(&self) -> Vec<SubtreeNode> {
        let active_leaf = self.conversation.active_leaf;
        let active_set: HashSet<MessageId> = active_leaf
            .map(|leaf| self.active_path(leaf).into_iter().map(|m| m.id).collect())
            .unwrap_or_default();

        let mut out = Vec::with_capacity(self.messages.len());
        let roots = self.children_of(None).to_vec();
        self.collect_subtree_nodes(&roots, 0, &active_set, active_leaf, &mut out);
        out
    }

    /// Aggregates token usage across the currently active branch.
    #[must_use]
    pub fn active_path_usage(&self) -> TokenUsage {
        self.current_active_path()
            .into_iter()
            .filter_map(|m| m.usage)
            .fold(TokenUsage::default(), |acc, u| acc + u)
    }

    /// Aggregates token usage across all messages in all branches of this conversation.
    #[must_use]
    pub fn total_usage(&self) -> TokenUsage {
        self.messages
            .values()
            .filter_map(|m| m.usage)
            .fold(TokenUsage::default(), |acc, u| acc + u)
    }

    fn record_preferred_ancestry(&mut self, start_id: MessageId) {
        let mut child = start_id;
        let limit = self.messages.len();
        for _ in 0..=limit {
            let Some(parent) = self.messages.get(&child).and_then(|m| m.parent_id) else {
                break;
            };
            self.preferred_child.insert(parent, child);
            child = parent;
        }
    }

    fn collect_subtree_nodes(
        &self,
        ids: &[MessageId],
        depth: usize,
        active_set: &HashSet<MessageId>,
        active_leaf: Option<MessageId>,
        out: &mut Vec<SubtreeNode>,
    ) {
        let sibling_count = ids.len();
        for (sibling_index, &msg_id) in ids.iter().enumerate() {
            let Some(msg) = self.messages.get(&msg_id) else {
                continue;
            };
            let kids = self.children_of(Some(msg_id)).to_vec();
            out.push(SubtreeNode {
                message_id: msg_id,
                parent_id: msg.parent_id,
                role: msg.role,
                preview: snippet_preview(&msg.content, 64),
                depth,
                sibling_index,
                sibling_count,
                is_on_active_path: active_set.contains(&msg_id),
                is_active_leaf: active_leaf == Some(msg_id),
                model_id: msg.model_id.clone(),
                status: msg.status.clone(),
                children: kids.clone(),
            });
            self.collect_subtree_nodes(&kids, depth + 1, active_set, active_leaf, out);
        }
    }
}

fn snippet_preview(content: &str, max_chars: usize) -> String {
    let first_line = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut chars = first_line.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}
