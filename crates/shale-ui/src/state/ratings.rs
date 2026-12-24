//! Ratings of replies and the editor of their notes.

use shale_core::{ModelRatings, RatedReply, ReplyRating, Thumb};

use super::ShaleUiState;
use super::types::AppMode;

/// The reply whose rating note is being written in this window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RatingNoteEditor {
    pub reply: RatedReply,
    /// Verdict the note is saved with. Follows changes made in other windows.
    pub thumb: Thumb,
}

impl ShaleUiState {
    /// Returns the ratings per model for the currently selected period, or `None`
    /// until the backend responds.
    #[must_use]
    pub fn displayed_ratings(&self) -> Option<&[ModelRatings]> {
        self.rating_summaries
            .get(&self.cost_period)
            .map(Vec::as_slice)
    }

    /// Returns the rating of `reply` if that reply is loaded in this window.
    #[must_use]
    pub fn rating(&self, reply: RatedReply) -> Option<&ReplyRating> {
        match reply {
            RatedReply::Message {
                conversation_id,
                message_id,
            } => self
                .active_tree
                .as_ref()
                .filter(|tree| tree.conversation().id == conversation_id)?
                .rating(message_id),
            RatedReply::ArenaColumn {
                session_id,
                column_index,
            } => self
                .arena_session
                .as_ref()
                .filter(|session| session.id == session_id)?
                .ratings
                .get(&column_index),
        }
    }

    /// Whether `reply` is part of the chat branch or Arena run that this window shows.
    #[must_use]
    pub(crate) fn shows_reply(&self, reply: RatedReply) -> bool {
        match reply {
            RatedReply::Message {
                conversation_id,
                message_id,
            } => {
                self.mode == AppMode::Chat
                    && self
                        .active_tree
                        .as_ref()
                        .is_some_and(|tree| tree.conversation().id == conversation_id)
                    && self.active_row_index(message_id).is_some()
            }
            RatedReply::ArenaColumn {
                session_id,
                column_index,
            } => {
                self.mode == AppMode::Arena
                    && self.arena_session.as_ref().is_some_and(|session| {
                        session.id == session_id && column_index < session.columns.len()
                    })
            }
        }
    }

    /// Row index of a rated chat reply on the open branch.
    pub(crate) fn rated_row(&self, reply: RatedReply) -> Option<usize> {
        match reply {
            RatedReply::Message { message_id, .. } => self.active_row_index(message_id),
            RatedReply::ArenaColumn { .. } => None,
        }
    }
}
