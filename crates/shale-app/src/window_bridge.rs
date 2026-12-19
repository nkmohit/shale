//! GPUI window bootstrap, multi-window spawner, and UI-engine event bridge helpers.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, WeakEntity, WindowBounds, WindowId, WindowOptions, px, size,
};
use shale_app::cli::{
    DbRecoveryNotice, adjust_event_for_secret_status, integrity_check_notification,
    secret_store_status_event,
};
use shale_app::{
    HotkeyEvent, RssDemandTracker, RssSnapshot, RssTelemetryControl, hotkey_event_to_core_event,
    rss_bytes_to_mib,
};
use shale_core::{AppCommand, ConversationId, CoreEvent, NotificationLevel};
use shale_store::Store;
use shale_store::secrets::{
    DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS, DeferredSecretStore, IntegrityCheckOutcome,
    run_throttled_integrity_check_weak,
};
use shale_ui::{
    CommandCallback, NewWindowCallback, RssVisibilityCallback, ShaleRootView, ShaleUiState,
};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::app_lifecycle::{ShutdownCoordinator, write_bench_ready_file};

/// Maximum number of queued [`CoreEvent`]s applied per UI event-loop wakeup.
const MAX_EVENTS_PER_TICK: usize = 64;

struct RssWindowEntry {
    window_id: Option<WindowId>,
    target: Option<(AnyWindowHandle, WeakEntity<ShaleRootView>)>,
}

struct RssWindowCoordinatorState {
    demand: RssDemandTracker,
    entries: HashMap<u64, RssWindowEntry>,
}

/// Coordinates live-RSS demand and snapshot delivery across all open GPUI windows
/// using a single watch-driven fan-out task and zero per-window polling timers.
pub(crate) struct RssWindowCoordinator {
    inner: Mutex<RssWindowCoordinatorState>,
}

impl RssWindowCoordinator {
    pub(crate) fn new(control: RssTelemetryControl) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(RssWindowCoordinatorState {
                demand: RssDemandTracker::new(control),
                entries: HashMap::new(),
            }),
        })
    }

    fn allocate_slot(&self) -> u64 {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = state.demand.allocate_slot();
        state.entries.insert(
            slot,
            RssWindowEntry {
                window_id: None,
                target: None,
            },
        );
        slot
    }

    fn visibility_callback(self: &Arc<Self>, slot: u64) -> RssVisibilityCallback {
        let coordinator = Arc::clone(self);
        Arc::new(move |visible| {
            coordinator.set_slot_visible(slot, visible);
        })
    }

    fn set_slot_visible(&self, slot: u64, visible: bool) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.entries.contains_key(&slot) {
            state.demand.set_slot_visible(slot, visible);
        }
    }

    fn attach_window(
        &self,
        slot: u64,
        window_handle: AnyWindowHandle,
        view: WeakEntity<ShaleRootView>,
    ) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.entries.get_mut(&slot) {
            entry.window_id = Some(window_handle.window_id());
            entry.target = Some((window_handle, view));
            if state.demand.is_slot_visible(slot) {
                state.demand.trigger_refresh_if_active();
            }
        }
    }

    pub(crate) fn unregister_window(&self, window_id: WindowId) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matching: Vec<u64> = state
            .entries
            .iter()
            .filter_map(|(&slot, entry)| (entry.window_id == Some(window_id)).then_some(slot))
            .collect();
        for slot in matching {
            state.entries.remove(&slot);
            state.demand.remove_slot(slot);
        }
    }

    fn remove_slots(&self, slots: &[u64]) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for &slot in slots {
            state.entries.remove(&slot);
            state.demand.remove_slot(slot);
        }
    }

    fn visible_targets(&self) -> Vec<(u64, AnyWindowHandle, WeakEntity<ShaleRootView>)> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .entries
            .iter()
            .filter_map(|(&slot, entry)| {
                if !state.demand.is_slot_visible(slot) {
                    return None;
                }
                entry
                    .target
                    .as_ref()
                    .map(|(handle, view)| (slot, *handle, view.clone()))
            })
            .collect()
    }
}

/// Spawns the single watch-driven RSS fan-out task shared across all windows: zero GPUI
/// timers and zero idle wakeups when paused or when RSS remains steady.
pub(crate) fn spawn_rss_fanout_task(
    cx: &mut gpui::App,
    rss_coordinator: Arc<RssWindowCoordinator>,
    mut rss_update_rx: watch::Receiver<RssSnapshot>,
    ui_stop: CancellationToken,
) {
    cx.spawn(async move |cx| {
        loop {
            let snapshot = tokio::select! {
                biased;
                () = ui_stop.cancelled() => break,
                changed = rss_update_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    *rss_update_rx.borrow_and_update()
                }
            };
            if snapshot.bytes == 0 {
                continue;
            }
            let rss_mb = rss_bytes_to_mib(snapshot.bytes);
            let targets = rss_coordinator.visible_targets();
            if targets.is_empty() {
                continue;
            }
            let mut closed_slots = Vec::new();
            for (slot_id, window_handle, weak_view) in targets {
                let updated = window_handle.update(cx, |_, window, cx| {
                    let _ = weak_view.update(cx, |view, cx| {
                        view.apply_rss_mb_if_visible(rss_mb, window, cx);
                    });
                });
                if updated.is_err() {
                    closed_slots.push(slot_id);
                }
            }
            if !closed_slots.is_empty() {
                rss_coordinator.remove_slots(&closed_slots);
            }
        }
    })
    .detach();
}

pub(crate) struct SecondaryWindowBridgeConfig {
    pub(crate) event_broadcaster: broadcast::Sender<CoreEvent>,
    pub(crate) new_window_rx: mpsc::UnboundedReceiver<Option<ConversationId>>,
    pub(crate) on_command: CommandCallback,
    pub(crate) on_new_window: NewWindowCallback,
    pub(crate) rss_atomic: Arc<AtomicU64>,
    pub(crate) rss_coordinator: Arc<RssWindowCoordinator>,
    pub(crate) deferred_secrets: Arc<DeferredSecretStore>,
    pub(crate) ui_stop: CancellationToken,
}

pub(crate) struct PrimaryWindowBridgeConfig {
    pub(crate) quick_ask: bool,
    pub(crate) recovery_notice: Option<DbRecoveryNotice>,
    pub(crate) bench_ready_file: Option<PathBuf>,
    pub(crate) on_command: CommandCallback,
    pub(crate) on_new_window: NewWindowCallback,
    pub(crate) event_rx: mpsc::UnboundedReceiver<CoreEvent>,
    pub(crate) hotkey_rx: mpsc::UnboundedReceiver<HotkeyEvent>,
    pub(crate) deferred_secrets: Arc<DeferredSecretStore>,
    pub(crate) rss_atomic: Arc<AtomicU64>,
    pub(crate) rss_coordinator: Arc<RssWindowCoordinator>,
    pub(crate) integrity_store: Weak<Store>,
    pub(crate) integrity_db_path: PathBuf,
    pub(crate) shutdown: Arc<ShutdownCoordinator>,
}

fn primary_window_options(quick_ask: bool, cx: &gpui::App) -> WindowOptions {
    if quick_ask {
        WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(680.), px(420.)), cx)),
            window_min_size: Some(size(px(520.), px(140.))),
            titlebar: None,
            ..Default::default()
        }
    } else {
        WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1440.), px(900.)), cx)),
            window_min_size: Some(size(px(900.), px(600.))),
            ..TitleBar::window_options()
        }
    }
}

fn secondary_window_options(cx: &gpui::App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::centered(None, size(px(1360.), px(860.)), cx)),
        window_min_size: Some(size(px(900.), px(600.))),
        ..TitleBar::window_options()
    }
}

/// Spawns the secondary workspace window listener sharing the single `ShaleEngine` & `Store`.
pub(crate) fn spawn_secondary_window_loop(cx: &mut gpui::App, cfg: SecondaryWindowBridgeConfig) {
    let SecondaryWindowBridgeConfig {
        event_broadcaster,
        mut new_window_rx,
        on_command,
        on_new_window,
        rss_atomic,
        rss_coordinator,
        deferred_secrets,
        ui_stop,
    } = cfg;

    cx.spawn(async move |cx| {
        loop {
            let target_conv = tokio::select! {
                biased;
                () = ui_stop.cancelled() => break,
                req = new_window_rx.recv() => match req {
                    Some(conv_id) => conv_id,
                    None => break,
                },
            };

            let mut win_rx = event_broadcaster.subscribe();
            let win_cmd = Arc::clone(&on_command);
            let win_new_win = Arc::clone(&on_new_window);
            let win_secrets = Arc::clone(&deferred_secrets);
            let win_stop = ui_stop.clone();

            let mut win_state = ShaleUiState::default();
            win_state.multi_window_scoped = true;
            win_state.pending_conversation_id = target_conv;
            win_state.perf.rss_mb = rss_bytes_to_mib(rss_atomic.load(Ordering::Relaxed));

            let sec_rss_slot = rss_coordinator.allocate_slot();
            let sec_rss_cb = rss_coordinator.visibility_callback(sec_rss_slot);
            let open_secondary = cx.update(|cx| {
                let opts = secondary_window_options(cx);
                gpui_kit::open_window(opts, cx, move |window, cx| {
                    cx.new(|cx| {
                        ShaleRootView::with_state(win_state, win_cmd, window, cx)
                            .with_new_window_callback(win_new_win)
                            .with_rss_visibility_callback(sec_rss_cb)
                    })
                })
            });

            let Ok((win_handle, win_view)) = open_secondary.await else {
                rss_coordinator.remove_slots(&[sec_rss_slot]);
                tracing::warn!("failed to open secondary Shale workspace window");
                continue;
            };

            rss_coordinator.attach_window(sec_rss_slot, win_handle, win_view.downgrade());

            // Hydrate SecretStoreStatus on the secondary window without duplicating
            // the startup warning notification toast.
            let probe_view = win_view.clone();
            let probe_secrets = Arc::clone(&win_secrets);
            let probe_win = win_handle;
            cx.spawn(async move |cx| {
                let status = cx
                    .background_executor()
                    .spawn(async move { probe_secrets.wait_status() })
                    .await;
                let status_event = secret_store_status_event(&status);
                let _ = probe_win.update(cx, |_, window, cx| {
                    probe_view.update(cx, |v, cx| {
                        v.apply_core_event(status_event, window, cx);
                    });
                });
            })
            .detach();

            // Hydrate the newly opened window with current state & requested conversation.
            (on_command)(AppCommand::SyncWindowState);
            if let Some(conv_id) = target_conv {
                (on_command)(AppCommand::SelectConversation {
                    conversation_id: conv_id,
                });
            }

            // Per-window broadcast CoreEvent consumer.
            let resync_cmd = Arc::clone(&on_command);
            cx.spawn(async move |cx| {
                loop {
                    let mut lagged_skipped: u64 = 0;
                    let first_event = tokio::select! {
                        biased;
                        () = win_stop.cancelled() => break,
                        res = win_rx.recv() => match res {
                            Ok(ev) => Some(ev),
                            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                                lagged_skipped = lagged_skipped.saturating_add(skipped);
                                None
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        },
                    };

                    let mut batch = Vec::with_capacity(8);
                    if let Some(ev) = first_event {
                        batch.push(ev);
                        while batch.len() < MAX_EVENTS_PER_TICK {
                            match win_rx.try_recv() {
                                Ok(ev) => batch.push(ev),
                                Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                                    lagged_skipped = lagged_skipped.saturating_add(skipped);
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                    }

                    if !batch.is_empty() {
                        let secret_status = win_secrets.try_status();
                        let updated = win_handle.update(cx, |_, window, cx| {
                            win_view.update(cx, |v, cx| {
                                for ev in batch {
                                    let ev =
                                        adjust_event_for_secret_status(ev, secret_status.as_ref());
                                    v.apply_core_event(ev, window, cx);
                                }
                            });
                        });
                        if updated.is_err() {
                            break;
                        }
                    }

                    if lagged_skipped > 0 {
                        tracing::warn!(
                            skipped = lagged_skipped,
                            "secondary window CoreEvent broadcast receiver lagged; resyncing workspace state"
                        );
                        (resync_cmd)(AppCommand::SyncWindowState);
                        let active_conv = win_handle.update(cx, |_, _, cx| {
                            win_view.read(cx).state().active_conversation_id()
                        });
                        match active_conv {
                            Ok(Some(conv_id)) => {
                                (resync_cmd)(AppCommand::SelectConversation {
                                    conversation_id: conv_id,
                                });
                            }
                            Ok(None) => {}
                            Err(_) => break,
                        }
                    }
                }
            })
            .detach();
        }
    })
    .detach();
}

/// Opens the primary GPUI window and bridges CoreEvents, keychain probe status,
/// throttled SQLite integrity checks, and global hotkeys into it.
pub(crate) fn spawn_primary_window_bridge(cx: &mut gpui::App, cfg: PrimaryWindowBridgeConfig) {
    let PrimaryWindowBridgeConfig {
        quick_ask,
        recovery_notice,
        bench_ready_file,
        on_command,
        on_new_window,
        mut event_rx,
        mut hotkey_rx,
        deferred_secrets,
        rss_atomic,
        rss_coordinator,
        integrity_store,
        integrity_db_path,
        shutdown,
    } = cfg;

    let mut initial_state = ShaleUiState::default();
    initial_state.multi_window_scoped = true;
    initial_state.accept_initial_conversation = !quick_ask;
    initial_state.perf.rss_mb = rss_bytes_to_mib(rss_atomic.load(Ordering::Relaxed));

    if let Some(notice) = recovery_notice {
        initial_state.push_notification(
            NotificationLevel::Warning,
            "Database Recovered",
            notice.notification_message(),
        );
    }

    let options = primary_window_options(quick_ask, cx);
    let primary_rss_slot = (!quick_ask).then(|| rss_coordinator.allocate_slot());
    let primary_rss_cb = primary_rss_slot.map(|slot| rss_coordinator.visibility_callback(slot));
    let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
        let view = cx.new(|cx| {
            if quick_ask {
                ShaleRootView::quick_ask_window(initial_state, on_command, window, cx)
            } else {
                let view = ShaleRootView::with_state(initial_state, on_command, window, cx)
                    .with_new_window_callback(on_new_window);
                if let Some(cb) = primary_rss_cb {
                    view.with_rss_visibility_callback(cb)
                } else {
                    view
                }
            }
        });
        if let Some(ready_path) = bench_ready_file {
            window.on_next_frame(move |_window, _cx| {
                if let Err(err) = write_bench_ready_file(&ready_path) {
                    tracing::warn!(
                        path = %ready_path.display(),
                        error = %err,
                        "failed to write SHALE_BENCH_READY_FILE sentinel"
                    );
                }
            });
        }
        view
    });

    // Bridge CoreEvents and off-thread keychain probe status into the primary
    // ShaleRootView without blocking the UI thread.
    cx.spawn(async move |cx| {
        let (window_handle, view) = match open_task.await {
            Ok(pair) => pair,
            Err(err) => {
                if let Some(slot) = primary_rss_slot {
                    rss_coordinator.remove_slots(&[slot]);
                }
                tracing::error!(error = %err, "failed to open Shale window");
                shutdown.begin_shutdown();
                cx.update(|cx| cx.quit());
                return;
            }
        };

        if let Some(slot) = primary_rss_slot {
            rss_coordinator.attach_window(slot, window_handle, view.downgrade());
        }

        // Monitor background OS keychain probe, inform the UI of the
        // resolved backend mode (keychain vs volatile session-only), and
        // surface an explicit warning notification if we fell back to
        // volatile memory.
        let probe_view = view.clone();
        let probe_secrets = Arc::clone(&deferred_secrets);
        cx.spawn(async move |cx| {
            let status = cx
                .background_executor()
                .spawn(async move { probe_secrets.wait_status() })
                .await;
            let status_event = secret_store_status_event(&status);
            let warning = status.warning_message();
            if warning.is_some() {
                tracing::warn!(
                    backend = status.label(),
                    "running with volatile in-memory secret store"
                );
            }
            let _ = window_handle.update(cx, |_, window, cx| {
                probe_view.update(cx, |v, cx| {
                    v.apply_core_event(status_event, window, cx);
                    if let Some(warning) = warning {
                        v.apply_core_event(
                            CoreEvent::Notification {
                                level: NotificationLevel::Warning,
                                title: "OS Keychain Unavailable".to_owned(),
                                message: warning,
                            },
                            window,
                            cx,
                        );
                    }
                });
            });
        })
        .detach();

        // Run a throttled weekly SQLite integrity check off the UI
        // thread after the window has opened so cold start never blocks
        // on a full-DB scan. Uses a Weak<Store> + separate read-only
        // connection + sqlite3_interrupt handle so it never blocks
        // interactive queries or shutdown drain / WAL checkpoint.
        let integrity_view = view.clone();
        let integrity_stop = shutdown.ui_stop_token();
        let integrity_cancel = shutdown.integrity_cancel_handle();
        cx.spawn(async move |cx| {
            let cancelled = tokio::select! {
                biased;
                () = integrity_stop.cancelled() => true,
                () = cx.background_executor().timer(Duration::from_secs(2)) => false,
            };
            if cancelled || integrity_stop.is_cancelled() || integrity_cancel.is_cancelled() {
                return;
            }
            let check_result = cx
                .background_executor()
                .spawn(async move {
                    run_throttled_integrity_check_weak(
                        &integrity_store,
                        chrono::Utc::now().timestamp(),
                        DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS,
                        &integrity_cancel,
                    )
                })
                .await;
            if integrity_stop.is_cancelled() {
                return;
            }
            match check_result {
                Ok(outcome) => {
                    match &outcome {
                        IntegrityCheckOutcome::Skipped => {}
                        IntegrityCheckOutcome::Healthy => {
                            tracing::debug!("background SQLite quick_check passed");
                        }
                        IntegrityCheckOutcome::Repaired { initial_finding } => {
                            tracing::warn!(
                                finding = %initial_finding,
                                "background SQLite quick_check repaired index inconsistency"
                            );
                        }
                        IntegrityCheckOutcome::NeedsUserAttention { detail } => {
                            tracing::warn!(
                                path = %integrity_db_path.display(),
                                detail = %detail,
                                "background SQLite quick_check reported an unresolved integrity issue"
                            );
                        }
                    }
                    if let Some(event) = integrity_check_notification(&integrity_db_path, &outcome) {
                        let _ = window_handle.update(cx, |_, window, cx| {
                            integrity_view.update(cx, |v, cx| {
                                v.apply_core_event(event, window, cx);
                            });
                        });
                    }
                }
                Err(err) => {
                    tracing::debug!(
                        error = %err,
                        "background SQLite integrity check skipped due to error"
                    );
                }
            }
        })
        .detach();

        // Stream global hotkey events into ShaleRootView so external
        // Quick Ask triggers activate the window and focus Quick Ask.
        let hotkey_view = view.clone();
        let hotkey_stop = shutdown.ui_stop_token();
        cx.spawn(async move |cx| {
            loop {
                let event = tokio::select! {
                    biased;
                    () = hotkey_stop.cancelled() => break,
                    maybe_ev = hotkey_rx.recv() => match maybe_ev {
                        Some(ev) => ev,
                        None => break,
                    },
                };
                if let Some(core_event) = hotkey_event_to_core_event(event) {
                    let updated = window_handle.update(cx, |_, window, cx| {
                        hotkey_view.update(cx, |v, cx| {
                            v.apply_core_event(core_event, window, cx);
                        });
                    });
                    if updated.is_err() {
                        break;
                    }
                }
            }
        })
        .detach();

        // Stream CoreEvents from the primary unbounded mpsc channel (created prior
        // to startup bootstrap so no early bootstrap events are missed, and dropped
        // cleanly if this window closes while secondary windows stay open).
        let bridge_stop = shutdown.ui_stop_token();
        loop {
            let first_event = tokio::select! {
                biased;
                () = bridge_stop.cancelled() => break,
                res = event_rx.recv() => match res {
                    Some(ev) => ev,
                    None => break,
                },
            };

            let mut batch = Vec::with_capacity(8);
            batch.push(first_event);
            while batch.len() < MAX_EVENTS_PER_TICK {
                match event_rx.try_recv() {
                    Ok(ev) => batch.push(ev),
                    Err(_) => break,
                }
            }

            let secret_status = deferred_secrets.try_status();
            let updated = window_handle.update(cx, |_, window, cx| {
                view.update(cx, |v, cx| {
                    for ev in batch {
                        let ev = adjust_event_for_secret_status(ev, secret_status.as_ref());
                        v.apply_core_event(ev, window, cx);
                    }
                });
            });
            if updated.is_err() {
                break;
            }
        }
    })
    .detach();
}
