//! Conversation tree and branching data structures.
//!
//! Messages inside a conversation form a rooted forest/tree connected by
//! `parent_id` links. Editing or regenerating any message creates a new sibling
//! branch without destroying earlier branches; activating a known node is
//! `O(depth)` and switching by sibling offset is `O(siblings + depth)`.

mod attachment;
mod branches;
mod conversation;
mod fast_ids;
mod find;
mod insert;
mod message;
mod totals;

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::branch_choice::before_active_leaf_moves;
use crate::ids::MessageId;
use crate::rating::ReplyRating;

pub(crate) use attachment::count_images;
pub use attachment::{
    Attachment, AttachmentKind, MAX_IMAGE_PIXELS, MCP_ATTACHMENT_PATH, web_origin,
};
pub use conversation::{
    Conversation, Folder, MAX_FOLDER_DEPTH, MAX_TAG_LENGTH, MAX_TAGS_PER_CONVERSATION,
    ModelBinding, normalize_tag, normalize_tags,
};
use fast_ids::IdMap;
pub(crate) use fast_ids::IdSet;
pub use message::{
    Message, MessageStatus, Role, StopReason, StreamErrorKind, move_text_to_reasoning,
    turn_request_count,
};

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

/// Topology-only row of the inspector branch map, in the same pre-order as [`SubtreeNode`].
///
/// Owns no heap data, so a map of a 10,000-message tree stays cheap to build and cache;
/// text is resolved through [`Message::preview_line`] only for the rows actually drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BranchMapRow {
    pub message_id: MessageId,
    pub depth: usize,
    pub sibling_index: usize,
    pub sibling_count: usize,
    pub is_on_active_path: bool,
    pub is_active_leaf: bool,
}

/// Search match result within a single message on the active conversation path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InChatMatch {
    /// Identifier of the matching message.
    pub message_id: MessageId,
    /// Zero-based index of the message along the active path.
    pub path_index: usize,
    /// Non-overlapping UTF-8 byte start offsets of each match in `message.content`.
    pub byte_offsets: Vec<usize>,
    /// Total number of non-overlapping matches in this message.
    pub match_count: usize,
}

/// In-memory indexed tree of all messages belonging to a [`Conversation`].
///
/// Supports `O(depth)` active path resolution and branch activation, `O(siblings)`
/// sibling lookup, non-destructive edit-and-branch, full conversation forking, and
/// branch map generation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationTree {
    conversation: Conversation,
    messages: IdMap<MessageId, Message>,
    children: IdMap<Option<MessageId>, Vec<MessageId>>,
    preferred_child: IdMap<MessageId, MessageId>,
    /// Kept beside the messages, not in them: see [`crate::rating`].
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    ratings: IdMap<MessageId, ReplyRating>,
}

impl ConversationTree {
    /// Returns the model that this chat continues with: the recorded one, or for a chat from an
    /// older version or an import the model that wrote the last answer on the active branch. A
    /// picture was one turn with another model, so the chat does not go on with that.
    #[must_use]
    pub fn bound_model(&self) -> Option<ModelBinding> {
        if let Some(binding) = &self.conversation.model_binding {
            return Some(binding.clone());
        }
        let mut cursor = self.conversation.active_leaf;
        while let Some(message) = cursor.and_then(|id| self.get(id)) {
            if message.role == Role::Assistant
                && let (Some(provider), Some(model_id)) = (message.provider_id, &message.model_id)
                && !model_id.trim().is_empty()
                && !crate::is_image_generation_model(model_id)
                && message.generated_image_count() == 0
            {
                return Some(ModelBinding {
                    provider_id: None,
                    provider,
                    model_id: model_id.clone(),
                    endpoint: None,
                    scanned_url: None,
                    chosen_by_user: false,
                });
            }
            cursor = message.parent_id;
        }
        None
    }

    /// Creates an empty tree for `conversation`.
    #[must_use]
    pub fn new(conversation: Conversation) -> Self {
        Self {
            conversation,
            messages: IdMap::default(),
            children: IdMap::default(),
            preferred_child: IdMap::default(),
            ratings: IdMap::default(),
        }
    }

    /// Returns the conversation metadata header.
    #[must_use]
    pub const fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// Returns a mutable reference to the conversation metadata header.
    ///
    /// Use [`Self::set_conversation`] when `active_leaf` may change, so that the
    /// branch choices are kept.
    pub fn conversation_mut(&mut self) -> &mut Conversation {
        &mut self.conversation
    }

    /// Replaces the conversation metadata header, which may move the active leaf.
    pub fn set_conversation(&mut self, conversation: Conversation) {
        self.activate(conversation.active_leaf);
        self.conversation = conversation;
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

    /// Returns the user's rating of message `id`, if it has one.
    #[must_use]
    pub fn rating(&self, id: MessageId) -> Option<&ReplyRating> {
        self.ratings.get(&id)
    }

    /// Sets the rating of message `id`, or takes it back with `None`. Does nothing
    /// if the tree has no such message.
    pub fn set_rating(&mut self, id: MessageId, rating: Option<ReplyRating>) {
        match rating {
            Some(rating) if self.messages.contains_key(&id) => {
                self.ratings.insert(id, rating);
            }
            _ => {
                self.ratings.remove(&id);
            }
        }
    }

    /// Iterates over all messages across all branches in arbitrary order.
    pub fn all_messages(&self) -> impl Iterator<Item = &Message> {
        self.messages.values()
    }

    /// Visits each message's attachments mutably without exposing tree topology fields.
    pub fn for_each_attachments_mut(&mut self, mut f: impl FnMut(&mut [Attachment])) {
        for message in self.messages.values_mut() {
            f(&mut message.attachments);
        }
    }

    /// Returns the number of branches, i.e. messages without a reply. Empty trees have none.
    #[must_use]
    pub fn branch_count(&self) -> usize {
        self.messages
            .keys()
            .filter(|id| self.children_of(Some(**id)).is_empty())
            .count()
    }

    /// Returns ordered direct children of `parent_id` (`None` for root messages).
    #[must_use]
    pub fn children_of(&self, parent_id: Option<MessageId>) -> &[MessageId] {
        self.children.get(&parent_id).map_or(&[], Vec::as_slice)
    }

    /// Every change of the active leaf goes through here, or through
    /// [`Self::set_conversation`], so that no branch choice is forgotten.
    fn activate(&mut self, leaf: Option<MessageId>) {
        let previous = self.conversation.active_leaf;
        let Ok(()) = before_active_leaf_moves(self, previous, leaf);
        self.conversation.active_leaf = leaf;
    }
}
