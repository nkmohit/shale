//! Opt-in multi-device sync. All runs, and turning sync on or off, share one
//! FIFO lane, so they never overlap and never touch the command loop.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use shale_core::{CoreEvent, SecretKey, SyncStatus};
use shale_store::{StoreError, SyncError, SyncReport};

use super::bootstrap::wait_for_bootstrap_signal;
use super::preferences::{load_preferences, read_preferences};
use super::scheduler::LaneKey;
use super::*;

/// How many conflict descriptions one notification spells out.
const MAX_LISTED_CONFLICTS: usize = 3;

/// In-memory state of the sync subsystem.
#[derive(Default)]
pub(super) struct SyncRuntime {
    /// Set while a run is waiting to start, so requests do not pile up.
    queued: AtomicBool,
    /// Problem of the last run. Automatic runs announce it only when it changes.
    problem: Mutex<Option<String>>,
    /// Devices whose changes the last run could not read yet.
    waiting_devices: AtomicUsize,
    /// Reports `true` once replies that a crash interrupted are marked as such. A run
    /// before that would leave them out or send an unfinished state.
    recovered: OnceLock<watch::Receiver<bool>>,
}

impl SyncRuntime {
    /// Makes every run wait for `recovered`.
    pub(super) fn wait_for_recovery(&self, recovered: watch::Receiver<bool>) {
        let _ = self.recovered.set(recovered);
    }
}

/// Runs a sync immediately and then on every interval tick until shutdown.
pub(super) async fn run_sync_timer(state: &Arc<EngineState>) {
    let mut ticker = tokio::time::interval(state.config.sync_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            () = state.shutdown.cancelled() => return,
            _ = ticker.tick() => dispatch_sync_now(state, false),
        }
    }
}

/// Queues one run unless one is already waiting to start.
pub(super) fn dispatch_sync_now(state: &Arc<EngineState>, requested_by_user: bool) {
    if state.sync.queued.swap(true, Ordering::SeqCst) {
        return;
    }
    let s = Arc::clone(state);
    state.enqueue_lane(LaneKey::Sync, async move {
        // Cleared first: a request made during the run wants changes the run may
        // already have passed, so it gets one of its own.
        s.sync.queued.store(false, Ordering::SeqCst);
        run_sync(&s, requested_by_user).await;
    });
}

pub(super) async fn handle_enable_sync(
    state: &Arc<EngineState>,
    folder_path: String,
    passphrase: SecretKey,
) {
    let store = Arc::clone(&state.store);
    let result = tokio::task::spawn_blocking(move || {
        store.enable_sync(Path::new(folder_path.trim()), &passphrase)
    })
    .await;
    match result {
        Ok(Ok(())) => {
            state.set_sync_problem(None);
            state.sync.waiting_devices.store(0, Ordering::SeqCst);
            run_sync(state, true).await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Sync Not Turned On",
                err.to_string(),
            );
        }
        Err(err) => tracing::error!(error = %err, "enable sync task panicked"),
    }
}

pub(super) async fn handle_disable_sync(state: &Arc<EngineState>) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.disable_sync()).await {
        Ok(Ok(())) => {
            state.set_sync_problem(None);
            state.sync.waiting_devices.store(0, Ordering::SeqCst);
            state.notify(
                NotificationLevel::Success,
                "Sync Turned Off",
                "Local data and the files in the sync folder were kept.",
            );
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Sync Not Turned Off",
                err.to_string(),
            );
        }
        Err(err) => tracing::error!(error = %err, "disable sync task panicked"),
    }
    state.emit_sync_status(false).await;
}

async fn run_sync(state: &Arc<EngineState>, requested_by_user: bool) {
    if let Some(mut recovered) = state.sync.recovered.get().cloned()
        && !wait_for_bootstrap_signal(&mut recovered, &state.shutdown).await
    {
        return;
    }
    match state.sync_status(true).await {
        Some(status) if status.folder_path.is_some() => {
            state.emit(CoreEvent::SyncStatusChanged { status });
        }
        // Off is the normal case, not worth an event or a message.
        _ => return,
    }

    let store = Arc::clone(&state.store);
    let shutdown = state.shutdown.clone();
    let result =
        tokio::task::spawn_blocking(move || store.run_sync(&|| shutdown.is_cancelled())).await;
    if state.shutdown.is_cancelled() {
        return;
    }
    let previous_problem = state.sync_problem();
    match result {
        Ok(Ok(report)) => {
            state
                .sync
                .waiting_devices
                .store(report.waiting_devices, Ordering::SeqCst);
            let problem = (!report.issues.is_empty()).then(|| report.issues.join("; "));
            state.set_sync_problem(problem.clone());
            publish_changes(state, &report).await;
            notify_result(state, &report, problem, previous_problem, requested_by_user);
        }
        Ok(Err(StoreError::Sync(SyncError::NotConfigured))) => {}
        Ok(Err(err)) => {
            let problem = err.to_string();
            state.set_sync_problem(Some(problem.clone()));
            if requested_by_user || previous_problem.as_ref() != Some(&problem) {
                state.notify(NotificationLevel::Error, "Sync Failed", problem);
            }
        }
        Err(err) => tracing::error!(error = %err, "sync task panicked"),
    }
    state.emit_sync_status(false).await;
}

/// Refreshes everything the merge may have changed.
async fn publish_changes(state: &Arc<EngineState>, report: &SyncReport) {
    if report.changes_received == 0 && !report.changed_local_data() {
        return;
    }
    // Cached trees predate the merge, and tasks in flight must not put theirs back.
    state.clear_tree_cache();
    for id in &report.conversations_deleted {
        state.emit(CoreEvent::ConversationDeleted {
            conversation_id: *id,
        });
    }
    for id in &report.conversations_changed {
        // A chat deleted here earlier can legitimately come back.
        state.clear_conversation_deleted(*id);
    }
    state.emit_conversations_loaded().await;
    if !report.conversations_changed.is_empty() {
        state.emit(CoreEvent::ConversationsSynced {
            conversation_ids: report.conversations_changed.clone(),
        });
    }
    if !report.conversations_deleted.is_empty() {
        // Their ratings are gone as well.
        state.dispatch_rating_summary();
    }
    if report.presets_changed {
        drop_missing_active_preset(state).await;
        state.emit_presets_updated().await;
    }
    if report.prompt_templates_changed {
        state.emit_prompt_templates_updated().await;
    }
    if report.preferences_changed {
        // Behind any save that is under way, so that an older value is never
        // announced after a newer one.
        let s = Arc::clone(state);
        state.enqueue_lane(LaneKey::Preferences, async move {
            reload_preferences(&s).await;
        });
    }
    state.emit_cost_summary().await;
}

/// Clears the selection if the selected preset was deleted on another device.
async fn drop_missing_active_preset(state: &Arc<EngineState>) {
    let store = Arc::clone(&state.store);
    let result = tokio::task::spawn_blocking(move || {
        if let Some(active) = store.get_setting(ACTIVE_PRESET_SETTING_KEY)?
            && !store
                .list_presets()?
                .iter()
                .any(|preset| preset.id.to_string() == active)
        {
            store.delete_setting(ACTIVE_PRESET_SETTING_KEY)?;
        }
        Ok::<_, StoreError>(())
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => state.report_persistence_error("Failed to check the active preset", err),
        Err(err) => tracing::error!(error = %err, "active preset check panicked"),
    }
}

async fn reload_preferences(state: &Arc<EngineState>) {
    if !state.preferences_loaded.load(Ordering::SeqCst) {
        load_preferences(state).await;
        return;
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || read_preferences(&store)).await {
        Ok(Ok(Some(decoded))) => {
            let mut preferences = decoded.preferences;
            // Sync never changes grants, and a withdrawn one may still be on disk.
            state.use_saved_always_allow(&mut preferences);
            state.keep_latest_web_search(&mut preferences);
            state.set_cached_preferences(&preferences);
            state.emit_preferences(preferences);
            state.reevaluate_monthly_spend_guardrail_from_cache();
        }
        Ok(Ok(None)) => {}
        Ok(Err(err)) => state.report_persistence_error("Failed to reload preferences", err),
        Err(err) => tracing::error!(error = %err, "reload preferences panicked"),
    }
}

fn notify_result(
    state: &EngineState,
    report: &SyncReport,
    problem: Option<String>,
    previous_problem: Option<String>,
    requested_by_user: bool,
) {
    if !report.conflicts.is_empty() {
        let mut lines =
            report.conflicts[..report.conflicts.len().min(MAX_LISTED_CONFLICTS)].join("; ");
        let hidden = report.conflicts.len().saturating_sub(MAX_LISTED_CONFLICTS);
        if hidden > 0 {
            lines.push_str(&format!("; and {hidden} more"));
        }
        state.notify(NotificationLevel::Warning, "Sync Merged Conflicts", lines);
    }
    match problem {
        Some(problem) => {
            if requested_by_user || previous_problem.as_ref() != Some(&problem) {
                state.notify(NotificationLevel::Warning, "Sync Incomplete", problem);
            }
        }
        None if requested_by_user => {
            let mut message = format!(
                "Sent {} and received {} changes.",
                report.changes_sent, report.changes_received
            );
            if report.waiting_devices > 0 {
                message.push_str(
                    " This device is not up to date yet: some files from other devices have not \
                     arrived in the sync folder. Shale keeps checking.",
                );
                state.notify(
                    NotificationLevel::Warning,
                    "Sync Waiting for Files",
                    message,
                );
            } else {
                state.notify(NotificationLevel::Success, "Sync Complete", message);
            }
        }
        None => {}
    }
}

impl EngineState {
    fn sync_problem(&self) -> Option<String> {
        self.sync.problem.lock().ok().and_then(|p| p.clone())
    }

    fn set_sync_problem(&self, problem: Option<String>) {
        if let Ok(mut slot) = self.sync.problem.lock() {
            *slot = problem;
        }
    }

    async fn sync_status(&self, in_progress: bool) -> Option<SyncStatus> {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || store.sync_setup()).await {
            Ok(Ok(Some(setup))) => Some(SyncStatus {
                folder_path: Some(setup.folder.display().to_string()),
                in_progress,
                last_synced_at: setup.last_synced_at,
                waiting_devices: self.sync.waiting_devices.load(Ordering::SeqCst),
                problem: self.sync_problem(),
            }),
            Ok(Ok(None)) => Some(SyncStatus::default()),
            Ok(Err(err)) => {
                self.report_persistence_error("Failed to read the sync setup", err);
                None
            }
            Err(err) => {
                tracing::error!(error = %err, "sync setup task panicked");
                None
            }
        }
    }

    pub(super) async fn emit_sync_status(&self, in_progress: bool) {
        if let Some(status) = self.sync_status(in_progress).await {
            self.emit(CoreEvent::SyncStatusChanged { status });
        }
    }
}
