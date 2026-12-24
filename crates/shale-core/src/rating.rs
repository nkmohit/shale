//! Ratings the user gives to replies, and their per-model totals.
//!
//! Ratings stay on this computer. They are kept apart from [`crate::Message`] and
//! [`crate::ArenaColumn`], the types that provider requests are built from, so a
//! rating or its note cannot end up in a request.

use serde::{Deserialize, Serialize};

use crate::arena::ArenaColumn;
use crate::ids::{ArenaSessionId, ConversationId, MessageId};
use crate::provider::ProviderKind;
use crate::tree::{Message, Role};

/// Longest note kept with a rating, in characters. Longer notes are cut.
pub const MAX_RATING_NOTE_CHARS: usize = 2_000;

/// Verdict of a [`ReplyRating`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Thumb {
    Up,
    Down,
}

/// The user's opinion of one reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyRating {
    pub thumb: Thumb,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl ReplyRating {
    /// Creates a rating. A blank note becomes `None`, and a note longer than
    /// [`MAX_RATING_NOTE_CHARS`] is cut.
    #[must_use]
    pub fn new(thumb: Thumb, note: Option<&str>) -> Self {
        let note = note
            .map(str::trim)
            .filter(|note| !note.is_empty())
            .map(|note| note.chars().take(MAX_RATING_NOTE_CHARS).collect());
        Self { thumb, note }
    }
}

/// Identifies a reply that can carry a rating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RatedReply {
    Message {
        conversation_id: ConversationId,
        message_id: MessageId,
    },
    ArenaColumn {
        session_id: ArenaSessionId,
        column_index: usize,
    },
}

/// Number of thumbs up and down given to the replies of one provider/model pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRatings {
    pub provider_kind: ProviderKind,
    pub model_id: String,
    pub up: u64,
    pub down: u64,
}

impl ModelRatings {
    /// Number of rated replies, which is what [`Self::approval_pct`] is based on.
    #[must_use]
    pub const fn rated(&self) -> u64 {
        self.up.saturating_add(self.down)
    }

    /// Share of thumbs up among the rated replies, or `None` if none is rated.
    #[must_use]
    pub fn approval_pct(&self) -> Option<f64> {
        (self.rated() > 0).then(|| self.up as f64 * 100.0 / self.rated() as f64)
    }
}

impl Message {
    /// Whether this is a finished reply with visible text from a known model.
    #[must_use]
    pub fn can_be_rated(&self) -> bool {
        self.role == Role::Assistant
            && !self.status.is_in_progress()
            && !self.content.trim().is_empty()
            && self.provider_id.is_some()
            && self.model_id.as_deref().is_some_and(|id| !id.is_empty())
    }
}

impl ArenaColumn {
    /// Whether this column holds a finished reply with visible text.
    #[must_use]
    pub fn can_be_rated(&self) -> bool {
        !self.status.is_in_progress()
            && !self.content.trim().is_empty()
            && !self.model_id.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_are_trimmed_limited_and_dropped_when_blank() {
        assert_eq!(ReplyRating::new(Thumb::Up, Some("  \n ")).note, None);
        assert_eq!(
            ReplyRating::new(Thumb::Down, Some(" wrong unit ")).note,
            Some("wrong unit".to_owned())
        );
        let long = "é".repeat(MAX_RATING_NOTE_CHARS + 5);
        let note = ReplyRating::new(Thumb::Down, Some(&long)).note.unwrap();
        assert_eq!(note.chars().count(), MAX_RATING_NOTE_CHARS);
    }

    #[test]
    fn approval_needs_at_least_one_rating() {
        let mut ratings = ModelRatings {
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            up: 0,
            down: 0,
        };
        assert_eq!(ratings.approval_pct(), None);
        ratings.up = 3;
        ratings.down = 1;
        assert_eq!(ratings.rated(), 4);
        assert_eq!(ratings.approval_pct(), Some(75.0));
    }
}
