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

            /// Whether Shale did not create this identifier itself.
            ///
            /// Shale creates version 7 UUIDs. Chat imports keep the identifiers
            /// of the other app or derive version 8 UUIDs from its data.
            #[must_use]
            pub fn is_foreign(&self) -> bool {
                self.0.get_version_num() != 7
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
define_id!(
    /// Unique identifier for an MCP tool invocation record.
    ToolCallId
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
    /// Unique identifier for an open UI window / client scope.
    WindowId
);
