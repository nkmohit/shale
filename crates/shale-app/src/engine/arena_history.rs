//! Browsing, reopening, and deleting persisted Arena sessions.

use std::sync::Arc;

use shale_core::{ArenaSessionId, ArenaSessionSummary, CoreEvent, NotificationLevel, WindowId};

use super::*;

impl EngineState {
    fn is_arena_session_active(&self, session_id: ArenaSessionId) -> bool {
        self.active_arenas
            .lock()
            .is_ok_and(|arenas| arenas.contains_key(&session_id))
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
            let mut sessions = Vec::with_capacity(rows.len().min(limit));
            let mut unreadable = 0_usize;
            for row in rows.into_iter().take(limit) {
                match row {
                    Ok(s) => sessions.push(ArenaSessionSummary::new(
                        &s,
                        state.is_arena_session_active(s.id),
                    )),
                    Err(err) => {
                        tracing::warn!(error = %err, "skipping unreadable arena session");
                        unreadable += 1;
                    }
                }
            }
            state.emit(CoreEvent::ArenaSessionsListed {
                window_id,
                sessions,
                has_more,
            });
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
    match tokio::task::spawn_blocking(move || store.load_arena_session(session_id)).await {
        Ok(Ok(mut session)) => {
            session.cancel_interrupted_columns();
            state.emit(CoreEvent::ArenaSessionLoaded {
                window_id,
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
