//! Stores the user's ratings of replies and publishes their per-model totals.

use std::sync::Arc;

use chrono::Utc;
use shale_core::{CoreEvent, NotificationLevel, RatedReply, ReplyRating};

use super::scheduler::LaneKey;
use super::*;

/// Stores or takes back one rating, then tells every window.
///
/// Runs in the lane of the rated chat or of the Arena, so it cannot overlap a command
/// that is loading, forking or deleting the same reply.
pub(super) async fn handle_rate_reply(
    state: &Arc<EngineState>,
    reply: RatedReply,
    rating: Option<ReplyRating>,
) {
    let store = Arc::clone(&state.store);
    let for_db = rating.clone();
    match tokio::task::spawn_blocking(move || store.set_reply_rating(reply, for_db.as_ref())).await
    {
        Ok(Ok(())) => {
            if let RatedReply::Message {
                conversation_id,
                message_id,
            } = reply
            {
                state.update_cached_rating(conversation_id, message_id, rating.clone());
            }
            state.emit(CoreEvent::ReplyRated { reply, rating });
            state.dispatch_rating_summary();
        }
        Ok(Err(shale_store::StoreError::NotFound { .. })) if state.is_reply_deleted(reply) => {}
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Rating Not Saved",
                format!("Could not save the rating: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "rate reply task panicked"),
    }
}

impl EngineState {
    fn is_reply_deleted(&self, reply: RatedReply) -> bool {
        matches!(reply, RatedReply::Message { conversation_id, .. }
            if self.is_conversation_deleted(conversation_id))
    }

    /// Recomputes the ratings for the period selected in Settings and publishes them.
    ///
    /// Must run after anything that changes or deletes ratings, or selects a period.
    /// The lane keeps the results in order, so the last one published is the newest.
    pub(super) fn dispatch_rating_summary(self: &Arc<Self>) {
        let state = Arc::clone(self);
        self.enqueue_lane(LaneKey::Ratings, async move {
            state.emit_rating_summary().await;
        });
    }

    async fn emit_rating_summary(self: &Arc<Self>) {
        let period = self
            .active_cost_period
            .lock()
            .map(|guard| *guard)
            .unwrap_or_default();
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || store.rating_summary(period, Utc::now())).await {
            Ok(Ok(by_model)) => self.emit(CoreEvent::RatingSummaryUpdated { period, by_model }),
            Ok(Err(err)) => tracing::warn!(error = %err, "failed to compute rating summary"),
            Err(err) => tracing::error!(error = %err, "rating summary task panicked"),
        }
    }
}
