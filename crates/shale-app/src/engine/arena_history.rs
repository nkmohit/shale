//! Browsing, reopening, and deleting persisted Arena sessions.

use std::sync::Arc;

use shale_core::{ArenaSessionId, ArenaSessionSummary, CoreEvent, NotificationLevel};

use super::*;

impl EngineState {
    fn is_arena_session_active(&self, session_id: ArenaSessionId) -> bool {
        self.active_arenas
            .lock()
            .is_ok_and(|arenas| arenas.contains_key(&session_id))
    }
}

pub(super) async fn handle_list_arena_sessions(state: &Arc<EngineState>, limit: usize) {
    let store = Arc::clone(&state.store);
    // One extra row tells the UI whether there is an older page to offer.
    let fetch = limit.saturating_add(1);
    match tokio::task::spawn_blocking(move || store.list_arena_sessions(fetch)).await {
        Ok(Ok(sessions)) => {
            let has_more = sessions.len() > limit;
            let sessions = sessions
                .iter()
                .take(limit)
                .map(|s| ArenaSessionSummary::new(s, state.is_arena_session_active(s.id)))
                .collect();
            state.emit(CoreEvent::ArenaSessionsListed { sessions, has_more });
        }
        Ok(Err(err)) => state.notify(
            NotificationLevel::Error,
            "Arena History",
            format!("Could not list past Arena runs: {err}"),
        ),
        Err(err) => tracing::error!(error = %err, "list_arena_sessions panicked"),
    }
}

pub(super) async fn handle_open_arena_session(
    state: &Arc<EngineState>,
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
    match tokio::task::spawn_blocking(move || store.load_arena_session(session_id)).await {
        Ok(Ok(mut session)) => {
            session.cancel_interrupted_columns();
            state.emit(CoreEvent::ArenaSessionLoaded {
                session: Box::new(session),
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
        Ok(Ok(deleted)) => {
            // Also emitted when the row was already gone, so stale history rows disappear.
            state.emit(CoreEvent::ArenaSessionDeleted { session_id });
            if deleted {
                // Spend totals are computed from stored sessions, so they just changed.
                state.emit_cost_summary().await;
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
