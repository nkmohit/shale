//! Browsing, reopening, and deleting persisted Arena sessions.

use std::sync::Arc;

use shale_core::{
    ArenaSessionId, ArenaSessionSummary, CoreEvent, MIN_GENERATION_WINDOW_MS, NotificationLevel,
    WindowId,
};

use super::*;

impl EngineState {
    pub(super) fn is_arena_session_active(&self, session_id: ArenaSessionId) -> bool {
        self.active_arenas
            .lock()
            .is_ok_and(|arenas| arenas.contains_key(&session_id))
    }

    /// Schedules a leaderboard recomputation on `LaneKey::Arena` so updates stay ordered with
    /// winner picks, deletions, and retries.
    pub(super) fn dispatch_arena_leaderboard(self: &Arc<Self>) {
        let state = Arc::clone(self);
        self.enqueue_lane(LaneKey::Arena, async move {
            state.emit_arena_leaderboard().await;
        });
    }

    /// Computes and broadcasts the latest Arena leaderboard snapshot off the async runtime.
    pub(super) async fn emit_arena_leaderboard(self: &Arc<Self>) {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || store.arena_leaderboard()).await {
            Ok(Ok(leaderboard)) => {
                self.emit(CoreEvent::ArenaLeaderboard { leaderboard });
            }
            Ok(Err(err)) => {
                tracing::error!(error = %err, "computing arena leaderboard failed");
                self.emit(CoreEvent::ArenaLeaderboardFailed);
            }
            Err(err) => {
                tracing::error!(error = %err, "arena leaderboard task panicked");
                self.emit(CoreEvent::ArenaLeaderboardFailed);
            }
        }
    }
}

pub(super) async fn handle_list_arena_sessions(
    state: &Arc<EngineState>,
    window_id: WindowId,
    limit: usize,
) {
    let store = Arc::clone(&state.store);
    // One extra row tells the UI whether there is an older page to offer.
    let fetch = limit.saturating_add(1);
    let error = match tokio::task::spawn_blocking(move || store.list_arena_sessions(fetch)).await {
        Ok(Ok(rows)) => {
            let has_more = rows.len() > limit;
            // Held until the list is sent: a run that ends meanwhile reports its end after the
            // list, so no window keeps showing it as running.
            let active_runs = state.active_arenas.lock().ok();
            let is_active = |id: &ArenaSessionId| {
                active_runs
                    .as_ref()
                    .is_some_and(|runs| runs.contains_key(id))
            };
            let mut sessions = Vec::with_capacity(rows.len().min(limit));
            let mut unreadable = 0_usize;
            for row in rows.into_iter().take(limit) {
                match row {
                    Ok(s) => sessions.push(ArenaSessionSummary::new(&s, is_active(&s.id))),
                    Err(err) => {
                        tracing::warn!(error = %err, "skipping unreadable arena session");
                        unreadable += 1;
                    }
                }
            }
            // A live run is billed, so it must be listed, and so be stoppable, even if its row
            // could not be stored or lies beyond this page.
            for run in active_runs.iter().flat_map(|runs| runs.values()) {
                if sessions.iter().all(|s| s.id != run.session.id) {
                    sessions.push(ArenaSessionSummary::new(&run.session, true));
                }
            }
            sessions.sort_by_key(|s| std::cmp::Reverse(s.created_at));
            state.emit(CoreEvent::ArenaSessionsListed {
                window_id,
                sessions,
                has_more,
            });
            drop(active_runs);
            if unreadable > 0 {
                let runs = if unreadable == 1 {
                    "1 past Arena run".to_owned()
                } else {
                    format!("{unreadable} past Arena runs")
                };
                state.notify(
                    NotificationLevel::Warning,
                    "Arena History",
                    format!("{runs} could not be read and will not be listed."),
                );
            }
            return;
        }
        Ok(Err(err)) => err.to_string(),
        Err(err) => err.to_string(),
    };
    tracing::error!(%error, "listing arena sessions failed");
    state.emit(CoreEvent::ArenaSessionsListFailed { window_id });
    state.notify(
        NotificationLevel::Error,
        "Arena History",
        format!("Could not list past Arena runs: {error}"),
    );
}

pub(super) async fn handle_open_arena_session(
    state: &Arc<EngineState>,
    window_id: WindowId,
    session_id: ArenaSessionId,
) {
    // The stored copy of a live run lags its stream, so a snapshot of it would miss deltas.
    if state.is_arena_session_active(session_id) {
        state.notify(
            NotificationLevel::Warning,
            "Arena Run In Progress",
            "Wait for this Arena run to finish before reopening it.",
        );
        return;
    }
    let store = Arc::clone(&state.store);
    let loaded = tokio::task::spawn_blocking(move || {
        let mut session = store.load_arena_session(session_id)?;
        if session.cancel_interrupted_columns() {
            // The store takes a rating only for a column that it knows as ended.
            store.save_arena_session(&session)?;
        }
        // The chat or the message it continued may have been deleted since. The run is then a
        // standalone one, or picking a winner and running it again would fail.
        let mut context_message_count = None;
        if let Some(context) = session.context {
            if store.conversation_exists(context.conversation_id)? {
                let tree = store.load_tree(context.conversation_id)?;
                let count = tree.active_path(context.leaf_id).len();
                context_message_count = (count > 0).then_some(count);
            }
            if context_message_count.is_none() {
                session.context = None;
            }
        }
        Ok::<_, shale_store::StoreError>((session, context_message_count))
    })
    .await;
    match loaded {
        Ok(Ok((mut session, context_message_count))) => {
            // Runs from before the shortest measured window have rates that mean nothing.
            for latency in session
                .columns
                .iter_mut()
                .filter_map(|c| c.latency.as_mut())
            {
                if latency.total_ms.saturating_sub(latency.ttft_ms) < MIN_GENERATION_WINDOW_MS {
                    latency.tokens_per_sec = 0.0;
                }
            }
            state.emit(CoreEvent::ArenaSessionLoaded {
                window_id,
                session: Box::new(session),
                context_message_count,
            });
        }
        Ok(Err(err)) => state.notify(
            NotificationLevel::Error,
            "Arena History",
            format!("Could not reopen this Arena run: {err}"),
        ),
        Err(err) => tracing::error!(error = %err, "load_arena_session panicked"),
    }
}

pub(super) async fn handle_delete_arena_session(
    state: &Arc<EngineState>,
    session_id: ArenaSessionId,
) {
    // Finishing columns upsert their session, which would bring a deleted live run back.
    if state.is_arena_session_active(session_id) {
        state.notify(
            NotificationLevel::Warning,
            "Arena Run In Progress",
            "Stop this Arena run before deleting it.",
        );
        return;
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.delete_arena_session(session_id)).await {
        // Also emitted when the row was already gone, so stale history rows disappear.
        // The usage ledger keeps the spend, so the totals do not change.
        Ok(Ok(deleted)) => {
            state.emit(CoreEvent::ArenaSessionDeleted { session_id });
            // Its ratings went with it.
            state.dispatch_rating_summary();
            if deleted {
                state.emit_arena_leaderboard().await;
            }
        }
        Ok(Err(err)) => state.notify(
            NotificationLevel::Error,
            "Delete Failed",
            format!("Could not delete this Arena run: {err}"),
        ),
        Err(err) => tracing::error!(error = %err, "delete_arena_session panicked"),
    }
}
