//! Chats, their folders, and the model a chat is bound to.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::folder_setup::FolderContext;
use crate::ids::{ConversationId, FolderId, MessageId, PresetId, ProviderId};
use crate::provider::{ModelParams, ProviderConfig, ProviderKind};
use crate::provider_choice::{EndpointClass, endpoint_class};

/// Sidebar folder for organizing conversations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub id: FolderId,
    pub name: String,
    pub sort_order: i32,
    /// Text put in front of the system prompt of chats that start in this folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Preset that chats started in this folder use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_preset_id: Option<PresetId>,
}

impl Folder {
    /// Creates a new folder with the given name and sort order.
    #[must_use]
    pub fn new(name: impl Into<String>, sort_order: i32) -> Self {
        Self {
            id: FolderId::new(),
            name: name.into(),
            sort_order,
            instructions: None,
            default_preset_id: None,
        }
    }
}

/// Provider card and model that a conversation continues with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelBinding {
    /// The exact card. [`ProviderId::UNRESOLVED`] means that nobody knows it and the user has to
    /// choose. `None` means the default address of a built-in kind that has no card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub model_id: String,
    /// Where the card pointed when the model was chosen for this chat. Unlike the card, it is
    /// still known after the card was removed or its address was edited. `None` if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<EndpointClass>,
    /// Address of a scanned local server that has no card yet. The chat belongs to the card that
    /// gets this address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_url: Option<String>,
    /// `true` if the user picked this model for this chat. `false` if the chat only started with
    /// the default model, or if that is unknown.
    #[serde(default)]
    pub chosen_by_user: bool,
}

impl ModelBinding {
    /// Whether the binding names a card, which may since have been removed.
    #[must_use]
    pub fn names_a_card(&self) -> bool {
        self.provider_id
            .is_some_and(|id| id != ProviderId::UNRESOLVED)
    }

    /// Whether the chat may be sent to `card` without asking the user.
    ///
    /// A chat that ran locally, or that may have done so, stays off hosted cards until the user
    /// picks a hosted model for it. Such a pick replaces this binding before the next request.
    /// For a card that the user picked by hand, an address that the user edited later counts.
    #[must_use]
    pub fn may_continue_on(&self, card: &ProviderConfig) -> bool {
        let may_have_run_locally = match self.endpoint {
            Some(class) => class == EndpointClass::Local,
            None => !self.names_a_card() && self.provider.can_run_locally(),
        };
        !may_have_run_locally
            || card.endpoint_class() == EndpointClass::Local
            || (self.chosen_by_user && self.provider_id == Some(card.id))
    }

    /// Returns where a request would go now, or `None` if the card is unclear or gone.
    #[must_use]
    pub fn current_endpoint(&self, cards: &[ProviderConfig]) -> Option<EndpointClass> {
        if self.names_a_card() {
            return cards
                .iter()
                .find(|c| Some(c.id) == self.provider_id && c.kind == self.provider)
                .map(ProviderConfig::endpoint_class);
        }
        if self.provider_id.is_some() {
            return self.scanned_url.as_deref().map(endpoint_class);
        }
        let has_default = !cards.iter().any(|c| c.kind == self.provider)
            && !self.provider.default_base_url().is_empty();
        has_default.then(|| endpoint_class(self.provider.default_base_url()))
    }
}

/// Metadata header for a conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conversation {
    pub id: ConversationId,
    pub title: String,
    pub folder_id: Option<FolderId>,
    /// This chat's own copy of what its folder told it. It outlives the folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_context: Option<FolderContext>,
    pub pinned: bool,
    pub preset_id: Option<PresetId>,
    /// Model this conversation is bound to; `None` until one is recorded (new,
    /// imported, or pre-binding chats).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_binding: Option<ModelBinding>,
    /// Sampling parameters and system prompt this conversation is bound to.
    ///
    /// This is a snapshot rather than a reference to the preset, so later preset
    /// edits do not change how an existing conversation continues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_params: Option<ModelParams>,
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
            folder_context: None,
            pinned: false,
            preset_id: None,
            model_binding: None,
            model_params: None,
            created_at: now,
            updated_at: now,
            active_leaf: None,
        }
    }
}
