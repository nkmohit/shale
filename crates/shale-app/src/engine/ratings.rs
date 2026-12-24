//! Stores the user's ratings of replies and publishes their per-model totals.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::Utc;
use shale_core::{CoreEvent, CostPeriod, NotificationLevel, RatedReply, ReplyRating};
use shale_store::{Store, StoreError};

use super::scheduler::LaneKey;
use super::*;

/// Ratings that were sent by a window but are not stored yet.
///
/// Closing the last window saves the note that is being written there and stops the engine
/// right after. The lanes drop their waiting work then, so `run_engine_loop` stores what
/// is left here before it returns.
#[derive(Default)]
pub(super) struct RatingQueue {
    waiting: Mutex<VecDeque<(RatedReply, Option<ReplyRating>)>>,
    /// Held while ratings are written, so that an older rating of a reply cannot be
    /// written after a newer one. Only for blocking threads.
    writing: Mutex<()>,
}

impl RatingQueue {
    pub(super) fn push(&self, reply: RatedReply, rating: Option<ReplyRating>) {
        self.lock_waiting().push_back((reply, rating));
    }

    fn lock_waiting(&self) -> MutexGuard<'_, VecDeque<(RatedReply, Option<ReplyRating>)>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes the oldest waiting rating of `reply` and returns it, or `None` if it has
    /// been written already.
    fn store_next(
        &self,
        store: &Store,
        reply: RatedReply,
    ) -> Option<(Option<ReplyRating>, Result<(), StoreError>)> {
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let (_, rating) = {
            let mut waiting = self.lock_waiting();
            let index = waiting.iter().position(|(rated, _)| *rated == reply)?;
            waiting.remove(index)?
        };
        let result = store.set_reply_rating(reply, rating.as_ref());
        Some((rating, result))
    }

    /// Writes every waiting rating in the order it was given.
    fn store_all(&self, store: &Store) {
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let waiting = std::mem::take(&mut *self.lock_waiting());
        for (reply, rating) in waiting {
            if let Err(err) = store.set_reply_rating(reply, rating.as_ref()) {
                tracing::warn!(error = %err, "could not save a rating while shutting down");
            }
        }
    }
}

/// Stores or takes back the oldest waiting rating of `reply`, then tells every window.
///
/// Runs in the lane of the rated chat or of the Arena, so it cannot overlap a command
/// that is loading, forking or deleting the same reply.
pub(super) async fn handle_rate_reply(state: &Arc<EngineState>, reply: RatedReply) {
    let db_state = Arc::clone(state);
    let stored = tokio::task::spawn_blocking(move || {
        db_state.rating_queue.store_next(&db_state.store, reply)
    })
    .await;
    match stored {
        Ok(None) => {}
        Ok(Some((rating, Ok(())))) => {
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
        Ok(Some((_, Err(StoreError::NotFound { .. })))) if state.is_reply_deleted(reply) => {}
        Ok(Some((_, Err(err)))) => {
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

    /// Stores the ratings that were still waiting when the engine was told to stop.
    pub(super) async fn store_waiting_ratings(self: &Arc<Self>) {
        let state = Arc::clone(self);
        if let Err(err) =
            tokio::task::spawn_blocking(move || state.rating_queue.store_all(&state.store)).await
        {
            tracing::error!(error = %err, "saving the last ratings panicked");
        }
    }

    /// Recomputes the ratings per model and publishes them for every period, because
    /// each window can show another one.
    ///
    /// Must run after anything that changes or deletes ratings. The lane keeps the
    /// results in order, so the last one published is the newest.
    pub(super) fn dispatch_rating_summary(self: &Arc<Self>) {
        let state = Arc::clone(self);
        self.enqueue_lane(LaneKey::Ratings, async move {
            state.emit_rating_summaries().await;
        });
    }

    async fn emit_rating_summaries(self: &Arc<Self>) {
        let store = Arc::clone(&self.store);
        let summaries = tokio::task::spawn_blocking(move || {
            let now = Utc::now();
            CostPeriod::ALL
                .into_iter()
                .map(|period| Ok((period, store.rating_summary(period, now)?)))
                .collect::<Result<Vec<_>, StoreError>>()
        })
        .await;
        match summaries {
            Ok(Ok(summaries)) => {
                for (period, by_model) in summaries {
                    self.emit(CoreEvent::RatingSummaryUpdated { period, by_model });
                }
            }
            Ok(Err(err)) => tracing::warn!(error = %err, "failed to compute rating summary"),
            Err(err) => tracing::error!(error = %err, "rating summary task panicked"),
        }
    }
}
