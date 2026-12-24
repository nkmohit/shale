//! GPUI window bootstrap, multi-window spawner, and UI-engine event bridge helpers.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use gpui_kit::component::TitleBar;
use gpui_kit::{AppContext as _, Entity, WeakEntity, WindowBounds, WindowOptions, px, size};
use shale_app::cli::{
    DatabaseLocationNotice, DbRecoveryNotice, adjust_event_for_secret_status,
    integrity_check_notification, secret_store_status_event,
};
use shale_app::{APP_ID, DeferredHotkeyDaemon, HotkeyEvent, HotkeyRequest};
use shale_core::{AppCommand, ConversationId, CoreEvent, NotificationLevel, WindowId};
use shale_store::Store;
use shale_store::secrets::{
    DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS, DeferredSecretStore, IntegrityCheckOutcome,
    run_throttled_integrity_check_weak,
};
use shale_ui::{CommandCallback, NewWindowCallback, ShaleRootView, ShaleUiState};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use crate::app_lifecycle::{ShutdownCoordinator, write_bench_ready_file};
use crate::hotkey_router::{HotkeyWindowRouter, run_hotkey_event_loop};

/// Maximum number of queued [`CoreEvent`]s applied per UI event-loop wakeup.
const MAX_EVENTS_PER_TICK: usize = 64;

/// Returns `false` for window-scoped [`CoreEvent`] variants that belong to a
/// different window, avoiding unnecessary cross-window wakes and updates.
fn should_deliver_event_to_window(event: &CoreEvent, target_window_id: WindowId) -> bool {
    match event {
        CoreEvent::SearchResults { window_id, .. } => *window_id == target_window_id,
        _ => true,
    }
}

pub(crate) struct SecondaryWindowBridgeConfig {
    pub(crate) event_broadcaster: broadcast::Sender<CoreEvent>,
    pub(crate) new_window_rx: mpsc::UnboundedReceiver<Option<ConversationId>>,
    pub(crate) on_command: CommandCallback,
    pub(crate) on_new_window: NewWindowCallback,
    pub(crate) rss_atomic: Arc<AtomicU64>,
    pub(crate) deferred_secrets: Arc<DeferredSecretStore>,
    pub(crate) hotkey_router: HotkeyWindowRouter,
    pub(crate) ui_stop: CancellationToken,
}

pub(crate) struct PrimaryWindowBridgeConfig {
    pub(crate) quick_ask: bool,
    pub(crate) recovery_notice: Option<DbRecoveryNotice>,
    pub(crate) location_notices: Vec<DatabaseLocationNotice>,
    /// Shown once when other users can write to the database folder.
    pub(crate) folder_warning: Option<String>,
    pub(crate) bench_ready_file: Option<PathBuf>,
    pub(crate) on_command: CommandCallback,
    pub(crate) on_new_window: NewWindowCallback,
    pub(crate) event_rx: mpsc::UnboundedReceiver<CoreEvent>,
    pub(crate) hotkey_rx: mpsc::UnboundedReceiver<HotkeyEvent>,
    pub(crate) hotkey_router: HotkeyWindowRouter,
    /// Optional main-thread hotkey starter scheduled after the first frame
    /// (populated on macOS where Carbon HIToolbox APIs are main-thread-only).
    pub(crate) deferred_hotkey_inline: Option<Arc<DeferredHotkeyDaemon>>,
    pub(crate) deferred_secrets: Arc<DeferredSecretStore>,
    pub(crate) rss_atomic: Arc<AtomicU64>,
    pub(crate) integrity_store: Weak<Store>,
    pub(crate) integrity_db_path: PathBuf,
    pub(crate) shutdown: Arc<ShutdownCoordinator>,
}

fn rss_bytes_to_mb(bytes: u64) -> f32 {
    if bytes > 0 {
        (bytes as f64 / (1024.0 * 1024.0)) as f32
    } else {
        0.0
    }
}

/// Applies Shale's application id to `options`.
///
/// Without an id, GPUI leaves the Wayland app id and X11 `WM_CLASS` unset, so shells
/// cannot match the window to its desktop entry, and `Window::activate_window` does
/// nothing on Wayland. Every window Shale opens must therefore go through this.
pub(crate) fn with_app_id(options: WindowOptions) -> WindowOptions {
    WindowOptions {
        app_id: Some(APP_ID.to_owned()),
        ..options
    }
}

/// Trades the strong root view handle for a weak one, plus a token that is cancelled when
/// the view is released (as soon as its window closes) or when the UI stops.
///
/// Per-window tasks end on this token. It takes the strong handle by value because one left
/// in a long-lived task, even as a shadowed variable, would keep the closed window's whole
/// UI state in memory and the token pending.
fn release_view_to_window(
    view: Entity<ShaleRootView>,
    ui_stop: &CancellationToken,
    cx: &gpui::App,
) -> (WeakEntity<ShaleRootView>, CancellationToken) {
    let closed = ui_stop.child_token();
    let on_release = closed.clone();
    cx.observe_release(&view, move |_, _| on_release.cancel())
        .detach();
    (view.downgrade(), closed)
}

fn primary_window_options(quick_ask: bool, cx: &gpui::App) -> WindowOptions {
    let options = if quick_ask {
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
    };
    with_app_id(options)
}

fn secondary_window_options(cx: &gpui::App) -> WindowOptions {
    with_app_id(WindowOptions {
        window_bounds: Some(WindowBounds::centered(None, size(px(1360.), px(860.)), cx)),
        window_min_size: Some(size(px(900.), px(600.))),
        ..TitleBar::window_options()
    })
}

/// Spawns the secondary workspace window listener sharing the single `ShaleEngine` & `Store`.
pub(crate) fn spawn_secondary_window_loop(cx: &mut gpui::App, cfg: SecondaryWindowBridgeConfig) {
    let SecondaryWindowBridgeConfig {
        event_broadcaster,
        mut new_window_rx,
        on_command,
        on_new_window,
        rss_atomic,
        deferred_secrets,
        hotkey_router,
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
            let win_rss = Arc::clone(&rss_atomic);
            let win_secrets = Arc::clone(&deferred_secrets);
            let win_hotkeys = hotkey_router.clone();

            let mut win_state = ShaleUiState::default();
            let win_id = win_state.window_id;
            win_state.multi_window_scoped = true;
            win_state.pending_conversation_id = target_conv;
            win_state.perf.rss_mb = rss_bytes_to_mb(win_rss.load(Ordering::Relaxed));

            let open_secondary = cx.update(|cx| {
                let opts = secondary_window_options(cx);
                gpui_kit::open_window(opts, cx, move |window, cx| {
                    let view = cx.new(|cx| {
                        ShaleRootView::with_state(win_state, win_cmd, window, cx)
                            .with_new_window_callback(win_new_win)
                    });
                    win_hotkeys.register(&view, window, cx);
                    view
                })
            });

            let Ok((win_handle, win_view)) = open_secondary.await else {
                tracing::warn!("failed to open secondary Shale workspace window");
                continue;
            };
            let (win_view, win_closed) =
                cx.update(|cx| release_view_to_window(win_view, &ui_stop, cx));

            // Hydrate SecretStoreStatus on the secondary window without duplicating
            // the startup warning notification toast.
            let probe_view = win_view.clone();
            let probe_secrets = Arc::clone(&win_secrets);
            let win_status_secrets = Arc::clone(&win_secrets);
            let probe_win = win_handle;
            cx.spawn(async move |cx| {
                let status = cx
                    .background_executor()
                    .spawn(async move { probe_secrets.wait_status() })
                    .await;
                let _ = probe_win.update(cx, |_, window, cx| {
                    // A late probe may have upgraded the store since the wait ended;
                    // never overwrite its event with the older status.
                    let status = win_status_secrets.try_status().unwrap_or(status);
                    let status_event = secret_store_status_event(&status);
                    let _ = probe_view.update(cx, |v, cx| {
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

            // Per-window 1s RSS updater.
            let rss_view = win_view.clone();
            let rss_closed = win_closed.clone();
            let rss_win = win_handle;
            cx.spawn(async move |cx| {
                loop {
                    let stopped = tokio::select! {
                        biased;
                        () = rss_closed.cancelled() => true,
                        () = cx.background_executor().timer(Duration::from_secs(1)) => false,
                    };
                    if stopped {
                        break;
                    }
                    let bytes = win_rss.load(Ordering::Relaxed);
                    if bytes == 0 {
                        continue;
                    }
                    let rss_mb = rss_bytes_to_mb(bytes);
                    let updated = rss_win.update(cx, |_, _, cx| {
                        let _ = rss_view.update(cx, |v, cx| {
                            if (v.state().perf.rss_mb - rss_mb).abs() >= 0.1 {
                                v.state_mut().perf.rss_mb = rss_mb;
                                cx.notify();
                            }
                        });
                    });
                    if updated.is_err() {
                        break;
                    }
                }
            })
            .detach();

            // Per-window broadcast CoreEvent consumer.
            let resync_cmd = Arc::clone(&on_command);
            cx.spawn(async move |cx| {
                loop {
                    let mut lagged_skipped: u64 = 0;
                    let first_event = tokio::select! {
                        biased;
                        () = win_closed.cancelled() => break,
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
                        if should_deliver_event_to_window(&ev, win_id) {
                            batch.push(ev);
                        }
                        let mut drained = 1usize;
                        while drained < MAX_EVENTS_PER_TICK {
                            match win_rx.try_recv() {
                                Ok(ev) => {
                                    drained += 1;
                                    if should_deliver_event_to_window(&ev, win_id) {
                                        batch.push(ev);
                                    }
                                }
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
                            let _ = win_view.update(cx, |v, cx| {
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
                            win_view.read_with(cx, |v, _| v.state().active_conversation_id())
                        });
                        match active_conv.flatten() {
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

/// Serves engine rebind and refresh requests on the app's single hotkey daemon,
/// one at a time, independently of which windows are open.
///
/// macOS Carbon calls must stay on the main thread, where this foreground task
/// runs. Other backends run on the background executor because a Wayland portal
/// can block on a user prompt.
pub(crate) fn spawn_hotkey_request_loop(
    cx: &mut gpui::App,
    mut requests: mpsc::UnboundedReceiver<HotkeyRequest>,
    daemon: Arc<DeferredHotkeyDaemon>,
    ui_stop: CancellationToken,
) {
    cx.spawn(async move |cx| {
        loop {
            let request = tokio::select! {
                biased;
                () = ui_stop.cancelled() => break,
                request = requests.recv() => match request {
                    Some(request) => request,
                    None => break,
                },
            };
            if cfg!(target_os = "macos") {
                daemon.handle_request(request);
            } else {
                let daemon = Arc::clone(&daemon);
                cx.background_executor()
                    .spawn(async move { daemon.handle_request(request) })
                    .await;
            }
        }
    })
    .detach();
}

/// Opens the primary GPUI window and bridges CoreEvents, keychain probe status,
/// throttled SQLite integrity checks, and live RSS telemetry into it. Also starts the
/// global hotkey loop, which serves every window and outlives the primary one.
pub(crate) fn spawn_primary_window_bridge(cx: &mut gpui::App, cfg: PrimaryWindowBridgeConfig) {
    let PrimaryWindowBridgeConfig {
        quick_ask,
        recovery_notice,
        location_notices,
        folder_warning,
        bench_ready_file,
        on_command,
        on_new_window,
        mut event_rx,
        hotkey_rx,
        hotkey_router,
        deferred_hotkey_inline,
        deferred_secrets,
        rss_atomic,
        integrity_store,
        integrity_db_path,
        shutdown,
    } = cfg;

    let mut initial_state = ShaleUiState::default();
    let primary_window_id = initial_state.window_id;
    initial_state.multi_window_scoped = true;
    initial_state.accept_initial_conversation = !quick_ask;
    initial_state.perf.rss_mb = rss_bytes_to_mb(rss_atomic.load(Ordering::Relaxed));

    if let Some(notice) = recovery_notice {
        initial_state.push_notification(
            NotificationLevel::Warning,
            "Database Recovered",
            notice.notification_message(),
        );
    }
    for notice in location_notices {
        initial_state.push_startup_notice(
            notice.acknowledge_id.as_deref(),
            notice.level,
            notice.title,
            notice.message,
        );
    }
    if let Some(message) = folder_warning {
        initial_state.push_notification(
            NotificationLevel::Warning,
            "Database Folder Is Shared",
            message,
        );
    }

    let options = primary_window_options(quick_ask, cx);
    let primary_hotkeys = hotkey_router.clone();
    let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
        let view = cx.new(|cx| {
            if quick_ask {
                ShaleRootView::quick_ask_window(initial_state, on_command, window, cx)
            } else {
                ShaleRootView::with_state(initial_state, on_command, window, cx)
                    .with_new_window_callback(on_new_window)
            }
        });
        primary_hotkeys.register(&view, window, cx);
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
        if let Some(hotkey_starter) = deferred_hotkey_inline {
            window.on_next_frame(move |_window, app| {
                app.spawn(async move |_cx| {
                    let _outcome = hotkey_starter.start_default_inline();
                })
                .detach();
            });
        }
        view
    });

    // Bridge CoreEvents, off-thread keychain probe status, and 1-second
    // live RSS updates into the primary ShaleRootView without blocking the UI thread.
    cx.spawn(async move |cx| {
        let (window_handle, view) = match open_task.await {
            Ok(pair) => pair,
            Err(err) => {
                tracing::error!(error = %err, "failed to open Shale window");
                shutdown.begin_shutdown();
                cx.update(|cx| cx.quit());
                return;
            }
        };
        let (view, window_closed) =
            cx.update(|cx| release_view_to_window(view, &shutdown.ui_stop_token(), cx));

        // Monitor background OS keychain probe, inform the UI of the
        // resolved backend mode (keychain vs volatile session-only), and
        // surface an explicit warning notification if we fell back to
        // volatile memory.
        let probe_view = view.clone();
        let probe_secrets = Arc::clone(&deferred_secrets);
        let status_secrets = Arc::clone(&deferred_secrets);
        cx.spawn(async move |cx| {
            let status = cx
                .background_executor()
                .spawn(async move { probe_secrets.wait_status() })
                .await;
            let _ = window_handle.update(cx, |_, window, cx| {
                // A late probe may have upgraded the store since the wait ended;
                // never overwrite its event with the older status.
                let status = status_secrets.try_status().unwrap_or(status);
                let status_event = secret_store_status_event(&status);
                let warning = status.warning_message();
                if warning.is_some() {
                    tracing::warn!(
                        backend = status.label(),
                        "running with volatile in-memory secret store"
                    );
                }
                let _ = probe_view.update(cx, |v, cx| {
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
                            let _ = integrity_view.update(cx, |v, cx| {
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

        // Periodic 1s live RSS telemetry updater (reads atomic updated off-thread).
        let rss_view = view.clone();
        let rss_source = Arc::clone(&rss_atomic);
        let rss_closed = window_closed.clone();
        cx.spawn(async move |cx| {
            loop {
                let stopped = tokio::select! {
                    biased;
                    () = rss_closed.cancelled() => true,
                    () = cx.background_executor().timer(Duration::from_secs(1)) => false,
                };
                if stopped {
                    break;
                }
                let bytes = rss_source.load(Ordering::Relaxed);
                if bytes == 0 {
                    continue;
                }
                let rss_mb = rss_bytes_to_mb(bytes);
                let updated = window_handle.update(cx, |_, _, cx| {
                    let _ = rss_view.update(cx, |v, cx| {
                        if (v.state().perf.rss_mb - rss_mb).abs() >= 0.1 {
                            v.state_mut().perf.rss_mb = rss_mb;
                            cx.notify();
                        }
                    });
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();

        // Route global hotkey events to the focused or most recently active
        // window. This starts once the primary window exists, so events emitted
        // during startup stay queued, but it outlives that window.
        let hotkey_stop = shutdown.ui_stop_token();
        cx.spawn(async move |cx| {
            run_hotkey_event_loop(hotkey_router, hotkey_rx, hotkey_stop, cx).await;
        })
        .detach();

        // Stream CoreEvents from the primary unbounded mpsc channel (created prior
        // to startup bootstrap so no early bootstrap events are missed, and dropped
        // cleanly if this window closes while secondary windows stay open).
        loop {
            let first_event = tokio::select! {
                biased;
                () = window_closed.cancelled() => break,
                res = event_rx.recv() => match res {
                    Some(ev) => ev,
                    None => break,
                },
            };

            let mut batch = Vec::with_capacity(8);
            if should_deliver_event_to_window(&first_event, primary_window_id) {
                batch.push(first_event);
            }
            let mut drained = 1usize;
            while drained < MAX_EVENTS_PER_TICK {
                match event_rx.try_recv() {
                    Ok(ev) => {
                        drained += 1;
                        if should_deliver_event_to_window(&ev, primary_window_id) {
                            batch.push(ev);
                        }
                    }
                    Err(_) => break,
                }
            }
            if batch.is_empty() {
                continue;
            }

            let secret_status = deferred_secrets.try_status();
            let updated = window_handle.update(cx, |_, window, cx| {
                let _ = view.update(cx, |v, cx| {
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

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use shale_app::{EngineConfig, HotkeyDaemon, MockHotkeyBackend, Platform, ShaleEngine};
    use shale_core::SecretStore;
    use shale_store::MemorySecretStore;

    use super::*;

    fn memory_secrets() -> Arc<DeferredSecretStore> {
        DeferredSecretStore::from_probe_fn(Duration::from_secs(5), || {
            Ok(Arc::new(MemorySecretStore::new()) as Arc<dyn SecretStore>)
        })
    }

    /// Closes the newest window and asserts that nothing keeps its view alive afterwards.
    ///
    /// The test clock stands still, so a task that only notices the closed window on its
    /// next one-second tick fails this too.
    fn close_newest_and_assert_released(router: &HotkeyWindowRouter, cx: &mut TestAppContext) {
        let (handle, view) = router.newest_window().expect("a registered window");
        assert!(view.upgrade().is_some(), "the view lives while it is open");
        cx.update_window(handle, |_, window, _| window.remove_window())
            .expect("window is open");
        cx.run_until_parked();
        assert!(
            view.upgrade().is_none(),
            "a closed window must release its root view"
        );
    }

    #[gpui::test]
    fn closed_secondary_window_releases_its_view_and_tasks(cx: &mut TestAppContext) {
        let router = HotkeyWindowRouter::default();
        let ui_stop = CancellationToken::new();
        let (events, initial_rx) = broadcast::channel(16);
        drop(initial_rx);
        let (new_window_tx, new_window_rx) = mpsc::unbounded_channel();
        // Stays 0, as on a system where sampling is not available.
        let rss_atomic = Arc::new(AtomicU64::new(0));
        cx.update(|cx| {
            gpui_kit::init(cx);
            spawn_secondary_window_loop(
                cx,
                SecondaryWindowBridgeConfig {
                    event_broadcaster: events.clone(),
                    new_window_rx,
                    on_command: Arc::new(|_| {}),
                    on_new_window: Arc::new(|_| {}),
                    rss_atomic: Arc::clone(&rss_atomic),
                    deferred_secrets: memory_secrets(),
                    hotkey_router: router.clone(),
                    ui_stop: ui_stop.clone(),
                },
            );
        });
        cx.run_until_parked();
        let idle_rss_handles = Arc::strong_count(&rss_atomic);

        for _ in 0..2 {
            new_window_tx.send(None).expect("window loop is alive");
            cx.run_until_parked();
            assert_eq!(events.receiver_count(), 1);
            assert!(Arc::strong_count(&rss_atomic) > idle_rss_handles);

            close_newest_and_assert_released(&router, cx);
            assert_eq!(
                events.receiver_count(),
                0,
                "the engine must stop copying events for a closed window"
            );
            assert_eq!(
                Arc::strong_count(&rss_atomic),
                idle_rss_handles,
                "the memory readout task must end with its window"
            );
        }
        ui_stop.cancel();
        cx.run_until_parked();
    }

    #[gpui::test]
    fn closed_primary_window_releases_its_view_and_tasks(cx: &mut TestAppContext) {
        // The shutdown coordinator needs an engine. It is not connected to the window.
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("open store"));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build runtime");
        let engine_config = EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        };
        let (engine, _engine_rx) =
            ShaleEngine::spawn_on(runtime.handle(), Arc::clone(&store), secrets, engine_config);
        let (backend, _hotkeys) = MockHotkeyBackend::new(Platform::MacOs);
        let (mut daemon, hotkey_rx) = HotkeyDaemon::new(Box::new(backend));
        let outcome = daemon.start_with_quick_ask();
        let shutdown = ShutdownCoordinator::new(
            engine,
            DeferredHotkeyDaemon::from_started(daemon, outcome),
            runtime,
            Arc::clone(&store),
        );

        let router = HotkeyWindowRouter::default();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let rss_atomic = Arc::new(AtomicU64::new(0));
        cx.update(|cx| {
            gpui_kit::init(cx);
            spawn_primary_window_bridge(
                cx,
                PrimaryWindowBridgeConfig {
                    quick_ask: false,
                    recovery_notice: None,
                    location_notices: Vec::new(),
                    folder_warning: None,
                    bench_ready_file: None,
                    on_command: Arc::new(|_| {}),
                    on_new_window: Arc::new(|_| {}),
                    event_rx,
                    hotkey_rx,
                    hotkey_router: router.clone(),
                    deferred_hotkey_inline: None,
                    deferred_secrets: memory_secrets(),
                    rss_atomic: Arc::clone(&rss_atomic),
                    integrity_store: Arc::downgrade(&store),
                    integrity_db_path: PathBuf::from("unused.db"),
                    shutdown: Arc::clone(&shutdown),
                },
            );
        });
        cx.run_until_parked();

        close_newest_and_assert_released(&router, cx);
        assert!(
            event_tx.is_closed(),
            "the event task must end with its window"
        );
        assert_eq!(
            Arc::strong_count(&rss_atomic),
            1,
            "the memory readout task must end with its window"
        );
        assert!(
            !shutdown.ui_stop_token().is_cancelled(),
            "closing one window must not stop the others"
        );
        shutdown.shutdown_and_wait();
        cx.run_until_parked();
    }

    #[test]
    fn window_bridge_filters_cross_window_search_results_only() {
        let win_a = WindowId::new();
        let win_b = WindowId::new();

        let ev_a = CoreEvent::SearchResults {
            window_id: win_a,
            request_seq: 1,
            query: "alpha".into(),
            hits: Vec::new(),
            elapsed_ms: 2,
        };
        let ev_b = CoreEvent::SearchResults {
            window_id: win_b,
            request_seq: 1,
            query: "beta".into(),
            hits: Vec::new(),
            elapsed_ms: 3,
        };
        let shared = CoreEvent::Notification {
            level: NotificationLevel::Info,
            title: "Info".into(),
            message: "Shared event".into(),
        };

        assert!(should_deliver_event_to_window(&ev_a, win_a));
        assert!(!should_deliver_event_to_window(&ev_a, win_b));
        assert!(should_deliver_event_to_window(&ev_b, win_b));
        assert!(!should_deliver_event_to_window(&ev_b, win_a));
        assert!(should_deliver_event_to_window(&shared, win_a));
        assert!(should_deliver_event_to_window(&shared, win_b));
    }

    #[gpui::test]
    fn every_window_carries_the_desktop_entry_app_id(cx: &mut TestAppContext) {
        // The release guard `linux_desktop_entry_matches_window_app_id` ties `APP_ID`
        // to the packaged desktop file.
        cx.update(|cx| {
            for (window, options) in [
                ("primary", primary_window_options(false, cx)),
                ("Quick Ask", primary_window_options(true, cx)),
                ("secondary", secondary_window_options(cx)),
            ] {
                assert_eq!(
                    options.app_id.as_deref(),
                    Some(APP_ID),
                    "{window} window must carry the application id"
                );
            }
        });
    }
}
