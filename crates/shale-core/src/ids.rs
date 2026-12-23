//! Strongly-typed UUID-backed identifiers for all Shale domain entities.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            /// Creates a new time-ordered UUIDv7 identifier.
            #[must_use]
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            /// Wraps an existing [`Uuid`].
            #[must_use]
            pub const fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            /// Returns the underlying [`Uuid`].
            #[must_use]
            pub const fn as_uuid(&self) -> Uuid {
                self.0
            }

            /// Whether this identifier marks something that came from outside,
            /// such as an imported chat.
            ///
            /// Shale creates version 7 UUIDs for its own data. An import never
            /// keeps one of those, see [`Self::to_foreign`].
            #[must_use]
            pub fn is_foreign(&self) -> bool {
                self.0.get_version_num() != 7
            }

            /// Creates a new time-ordered identifier that [`Self::is_foreign`].
            #[must_use]
            pub fn new_foreign() -> Self {
                Self::new().to_foreign()
            }

            /// Returns this identifier in a form that [`Self::is_foreign`].
            ///
            /// A version 7 UUID becomes the version 8 UUID with the same other
            /// bits, so the same input always gives the same result and the order
            /// stays. Every other identifier is foreign already and does not change.
            #[must_use]
            pub fn to_foreign(self) -> Self {
                if self.is_foreign() {
                    self
                } else {
                    self.with_version(8)
                }
            }

            /// The identifiers under which data with this one can already be stored:
            /// the one that Shale gave it, and the one it got from an import.
            #[must_use]
            pub fn known_forms(self) -> [Self; 2] {
                match self.0.get_version_num() {
                    7 | 8 => [self.with_version(7), self.with_version(8)],
                    _ => [self, self],
                }
            }

            fn with_version(self, version: u8) -> Self {
                let mut bytes = self.0.into_bytes();
                bytes[6] = (bytes[6] & 0x0F) | (version << 4);
                Self(Uuid::from_bytes(bytes))
            }

            /// Parses an identifier from a standard UUID string representation.
            pub fn parse_str(input: &str) -> Result<Self, uuid::Error> {
                Uuid::parse_str(input).map(Self)
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = uuid::Error;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::parse_str(s)
            }
        }

        impl From<Uuid> for $name {
            fn from(value: Uuid) -> Self {
                Self(value)
            }
        }

        impl From<$name> for Uuid {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}

define_id!(
    /// Unique identifier for a conversation.
    ConversationId
);
define_id!(
    /// Unique identifier for a message node inside a conversation tree.
    MessageId
);
define_id!(
    /// Unique identifier for an assistant preset.
    PresetId
);
define_id!(
    /// Unique identifier for a configured model provider.
    ProviderId
);

impl ProviderId {
    /// Marks a selection whose provider card is not decided, such as a model of a scanned server
    /// that has no card.
    ///
    /// It never names a card, so requests that carry it are refused, also after a restart. A
    /// missing ID would instead allow the only card of the same kind to stand in.
    pub const UNRESOLVED: Self = Self::from_uuid(Uuid::nil());
}
define_id!(
    /// Unique identifier for an MCP tool invocation record.
    ToolCallId
);
define_id!(
    /// Unique identifier for a pending MCP elicitation (server request for user input).
    ElicitationId
);
define_id!(
    /// Unique identifier for a multi-model arena comparison session.
    ArenaSessionId
);
define_id!(
    /// Unique identifier for a conversation folder.
    FolderId
);
define_id!(
    /// Unique identifier for a message attachment.
    AttachmentId
);
define_id!(
    /// Unique identifier correlating a composer's MCP request with its reply.
    McpRequestId
);
define_id!(
    /// Unique identifier for one dictation or read-aloud session.
    VoiceSessionId
);
define_id!(
    /// Unique identifier for an open UI window / client scope.
    WindowId
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_identifiers_are_stable_and_keep_their_order() {
        let (first, second) = (MessageId::new(), MessageId::new());
        assert!(!first.is_foreign());
        assert!(first.to_foreign().is_foreign() && MessageId::new_foreign().is_foreign());
        assert_eq!(first.to_foreign(), first.to_foreign().to_foreign());
        assert_eq!(
            first.cmp(&second),
            first.to_foreign().cmp(&second.to_foreign())
        );
        assert_eq!(first.known_forms(), first.to_foreign().known_forms());
        assert_eq!(first.known_forms(), [first, first.to_foreign()]);

        // Identifiers of other apps stay as they are.
        let other = MessageId::parse_str("c3333333-3333-4333-8333-333333333333").unwrap();
        assert!(other.is_foreign());
        assert_eq!(other.to_foreign(), other);
        assert_eq!(other.known_forms(), [other, other]);
    }
}
