//! GPUI window bootstrap, multi-window spawner, and UI-engine event bridge helpers.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use gpui_kit::component::TitleBar;
use gpui_kit::{AppContext as _, WindowBounds, WindowOptions, px, size};
use shale_app::cli::{
    DbRecoveryNotice, adjust_event_for_secret_status, integrity_check_notification,
    secret_store_status_event,
};
use shale_app::{APP_ID, DeferredHotkeyDaemon, HotkeyEvent, HotkeyRequest};
use shale_core::{
    AppCommand, ConversationId, CoreEvent, Notice, NoticeScope, NotificationLevel, WindowId,
};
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
use crate::notice_router::{NoticeRouter, run_notice_loop};

/// Maximum number of queued [`CoreEvent`]s applied per UI event-loop wakeup.
const MAX_EVENTS_PER_TICK: usize = 64;

/// Returns `false` for window-scoped [`CoreEvent`] variants that belong to a
/// different window, avoiding unnecessary cross-window wakes and updates.
fn should_deliver_event_to_window(
    event: &CoreEvent,
    target_window_id: WindowId,
    is_primary: bool,
) -> bool {
    match event {
        CoreEvent::SearchResults { window_id, .. }
        | CoreEvent::ArenaSessionsListed { window_id, .. }
        | CoreEvent::ArenaSessionsListFailed { window_id }
        | CoreEvent::ArenaSessionLoaded { window_id, .. } => *window_id == target_window_id,
        // `NoticeRouter` picks the window for these.
        CoreEvent::Notification { .. } => false,
        // The engine knows the primary window as `None`.
        CoreEvent::ConversationLoadFailed { window_id, .. } => {
            window_id.map_or(is_primary, |id| id == target_window_id)
        }
        _ => true,
    }
}

pub(crate) struct SecondaryWindowBridgeConfig {
    pub(crate) event_broadcaster: broadcast::Sender<CoreEvent>,
    pub(crate) new_window_rx: mpsc::UnboundedReceiver<Option<ConversationId>>,
    /// Sends a command to the engine on behalf of the given secondary window.
    pub(crate) on_window_command: Arc<dyn Fn(WindowId, AppCommand) + Send + Sync>,
    pub(crate) on_new_window: NewWindowCallback,
    pub(crate) rss_atomic: Arc<AtomicU64>,
    pub(crate) deferred_secrets: Arc<DeferredSecretStore>,
    pub(crate) hotkey_router: HotkeyWindowRouter,
    pub(crate) ui_stop: CancellationToken,
}

pub(crate) struct PrimaryWindowBridgeConfig {
    pub(crate) quick_ask: bool,
    pub(crate) recovery_notice: Option<DbRecoveryNotice>,
    pub(crate) bench_ready_file: Option<PathBuf>,
    pub(crate) on_command: CommandCallback,
    pub(crate) on_new_window: NewWindowCallback,
    pub(crate) event_rx: mpsc::UnboundedReceiver<CoreEvent>,
    pub(crate) notice_rx: Option<mpsc::UnboundedReceiver<Notice>>,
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
fn with_app_id(options: WindowOptions) -> WindowOptions {
    WindowOptions {
        app_id: Some(APP_ID.to_owned()),
        ..options
    }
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
        on_window_command,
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
            let mut win_state = ShaleUiState::default();
            let win_id = win_state.window_id;
            // Tag everything this window sends (including its own lag resyncs) so its
            // selections never supersede another window's in-flight load.
            let send_window_command = Arc::clone(&on_window_command);
            let on_command: CommandCallback =
                Arc::new(move |cmd: AppCommand| send_window_command(win_id, cmd));
            let win_cmd = Arc::clone(&on_command);
            let win_new_win = Arc::clone(&on_new_window);
            let win_rss = Arc::clone(&rss_atomic);
            let win_secrets = Arc::clone(&deferred_secrets);
            let win_hotkeys = hotkey_router.clone();
            let win_stop = ui_stop.clone();

            win_state.multi_window_scoped = true;
            win_state.notices_shown_by_app = true;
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

            // Per-window 1s RSS updater.
            let rss_view = win_view.clone();
            let rss_stop = win_stop.clone();
            let rss_win = win_handle;
            cx.spawn(async move |cx| {
                loop {
                    let stopped = tokio::select! {
                        biased;
                        () = rss_stop.cancelled() => true,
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
                        rss_view.update(cx, |v, cx| {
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
                        if should_deliver_event_to_window(&ev, win_id, false) {
                            batch.push(ev);
                        }
                        let mut drained = 1usize;
                        while drained < MAX_EVENTS_PER_TICK {
                            match win_rx.try_recv() {
                                Ok(ev) => {
                                    drained += 1;
                                    if should_deliver_event_to_window(&ev, win_id, false) {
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
                            win_view.update(cx, |v, cx| {
                                for ev in batch {
                                    let ev =
                                        adjust_event_for_secret_status(ev, secret_status.as_ref());
                                    v.apply_core_event(ev, window, cx);
                                }
                                // After another lag, the resync below chooses again.
                                if lagged_skipped == 0 {
                                    v.state_mut().take_deferred_resync()
                                } else {
                                    None
                                }
                            })
                        });
                        match updated {
                            Ok(Some(conversation_id)) => {
                                (resync_cmd)(AppCommand::SelectConversation { conversation_id });
                            }
                            Ok(None) => {}
                            Err(_) => break,
                        }
                    }

                    if lagged_skipped > 0 {
                        tracing::warn!(
                            skipped = lagged_skipped,
                            "secondary window CoreEvent broadcast receiver lagged; resyncing workspace state"
                        );
                        (resync_cmd)(AppCommand::SyncWindowState);
                        let resync_conv = win_handle.update(cx, |_, _, cx| {
                            win_view.update(cx, |v, _| v.state_mut().begin_lag_resync())
                        });
                        match resync_conv {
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
        bench_ready_file,
        on_command,
        on_new_window,
        mut event_rx,
        notice_rx,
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
    initial_state.notices_shown_by_app = true;
    initial_state.accept_initial_conversation = !quick_ask;
    initial_state.perf.rss_mb = rss_bytes_to_mb(rss_atomic.load(Ordering::Relaxed));

    if let Some(notice) = recovery_notice {
        initial_state.push_notification(
            NotificationLevel::Warning,
            "Database Recovered",
            notice.notification_message(),
        );
    }

    let notices = NoticeRouter::new(hotkey_router.clone(), Arc::clone(&deferred_secrets), cx);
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

        // Monitor background OS keychain probe, inform the UI of the
        // resolved backend mode (keychain vs volatile session-only), and
        // surface an explicit warning notification if we fell back to
        // volatile memory.
        let probe_view = view.clone();
        let probe_secrets = Arc::clone(&deferred_secrets);
        let status_secrets = Arc::clone(&deferred_secrets);
        let status_notices = notices.clone();
        cx.spawn(async move |cx| {
            let status = cx
                .background_executor()
                .spawn(async move { probe_secrets.wait_status() })
                .await;
            // A late probe may have upgraded the store since the wait ended;
            // never overwrite its event with the older status.
            let status = status_secrets.try_status().unwrap_or(status);
            let status_event = secret_store_status_event(&status);
            let _ = window_handle.update(cx, |_, window, cx| {
                probe_view.update(cx, |v, cx| v.apply_core_event(status_event, window, cx));
            });
            if let Some(message) = status.warning_message() {
                tracing::warn!(
                    backend = status.label(),
                    "running with volatile in-memory secret store"
                );
                let notice = Notice {
                    scope: NoticeScope::App,
                    level: NotificationLevel::Warning,
                    title: "OS Keychain Unavailable".to_owned(),
                    message,
                };
                cx.update(|cx| status_notices.show(notice, cx));
            }
        })
        .detach();

        // Run a throttled weekly SQLite integrity check off the UI
        // thread after the window has opened so cold start never blocks
        // on a full-DB scan. Uses a Weak<Store> + separate read-only
        // connection + sqlite3_interrupt handle so it never blocks
        // interactive queries or shutdown drain / WAL checkpoint.
        let integrity_notices = notices.clone();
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
                    if let Some(notice) =
                        integrity_check_notification(&integrity_db_path, &outcome)
                            .and_then(|event| event.notice())
                    {
                        cx.update(|cx| integrity_notices.show(notice, cx));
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
        let rss_stop = shutdown.ui_stop_token();
        cx.spawn(async move |cx| {
            loop {
                let stopped = tokio::select! {
                    biased;
                    () = rss_stop.cancelled() => true,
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
                    rss_view.update(cx, |v, cx| {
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

        // Show the engine's notices. Like the hotkey loop, this starts once the primary
        // window exists, so earlier notices stay queued, and it outlives that window.
        if let Some(notice_rx) = notice_rx {
            let notice_stop = shutdown.ui_stop_token();
            cx.spawn(async move |cx| {
                run_notice_loop(notices, notice_rx, notice_stop, cx).await;
            })
            .detach();
        }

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
            if should_deliver_event_to_window(&first_event, primary_window_id, true) {
                batch.push(first_event);
            }
            let mut drained = 1usize;
            while drained < MAX_EVENTS_PER_TICK {
                match event_rx.try_recv() {
                    Ok(ev) => {
                        drained += 1;
                        if should_deliver_event_to_window(&ev, primary_window_id, true) {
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

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use shale_core::{Conversation, ConversationTree, SecretStore};
    use shale_store::secrets::MemorySecretStore;

    use super::*;

    #[test]
    fn window_bridge_filters_events_of_other_windows_and_all_notices() {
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
        let list_a = CoreEvent::ArenaSessionsListed {
            window_id: win_a,
            sessions: Vec::new(),
            has_more: false,
        };
        let shared = CoreEvent::ArenaRunEnded {
            session_id: shale_core::ArenaSessionId::new(),
        };
        let notice = CoreEvent::Notification {
            level: NotificationLevel::Info,
            title: "Info".into(),
            message: "Shown by the notice router".into(),
        };

        assert!(should_deliver_event_to_window(&ev_a, win_a, false));
        assert!(!should_deliver_event_to_window(&ev_a, win_b, false));
        assert!(should_deliver_event_to_window(&ev_b, win_b, false));
        assert!(!should_deliver_event_to_window(&ev_b, win_a, false));
        assert!(should_deliver_event_to_window(&shared, win_a, false));
        assert!(should_deliver_event_to_window(&shared, win_b, false));
        // Every window lists a run that is going, so that it can be stopped from there.
        let started = CoreEvent::ArenaStarted {
            window_id: win_a,
            session: Box::new(
                shale_core::ArenaSession::new(
                    "Compare",
                    vec![shale_core::ArenaColumn::new(
                        shale_core::ProviderKind::OpenAi,
                        "gpt-4.1",
                        shale_core::ModelParams::default(),
                    )],
                )
                .expect("valid session"),
            ),
        };
        assert!(should_deliver_event_to_window(&started, win_b, false));
        assert!(should_deliver_event_to_window(&list_a, win_a, false));
        assert!(!should_deliver_event_to_window(&list_a, win_b, false));
        assert!(!should_deliver_event_to_window(&notice, win_a, false));
    }

    #[test]
    fn failed_load_reaches_only_the_window_that_asked() {
        let (window, other) = (WindowId::new(), WindowId::new());
        let failed = |window_id| CoreEvent::ConversationLoadFailed {
            window_id,
            conversation_id: ConversationId::new(),
        };

        let secondary = failed(Some(window));
        assert!(should_deliver_event_to_window(&secondary, window, false));
        assert!(!should_deliver_event_to_window(&secondary, other, false));
        assert!(!should_deliver_event_to_window(&secondary, other, true));

        let primary = failed(None);
        assert!(should_deliver_event_to_window(&primary, window, true));
        assert!(!should_deliver_event_to_window(&primary, window, false));
    }

    /// Issue #482: a window that lags while it waits for a chat that cannot be opened must
    /// reload the chat on screen, both at once and after every later lag.
    #[gpui::test]
    fn lagging_secondary_window_recovers_from_selecting_a_deleted_chat(cx: &mut TestAppContext) {
        let (events, _) = broadcast::channel(2);
        let (new_window_tx, new_window_rx) = mpsc::unbounded_channel();
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let ui_stop = CancellationToken::new();
        let _stop_on_exit = ui_stop.clone().drop_guard();
        let secrets = DeferredSecretStore::from_probe_fn(Duration::from_secs(5), || {
            Ok(Arc::new(MemorySecretStore::new()) as Arc<dyn SecretStore>)
        });
        cx.update(|cx| {
            gpui_kit::init(cx);
            spawn_secondary_window_loop(
                cx,
                SecondaryWindowBridgeConfig {
                    event_broadcaster: events.clone(),
                    new_window_rx,
                    on_window_command: Arc::new(move |_, command| {
                        let _ = command_tx.send(command);
                    }),
                    on_new_window: Arc::new(|_| {}),
                    rss_atomic: Arc::new(AtomicU64::new(0)),
                    deferred_secrets: secrets,
                    hotkey_router: HotkeyWindowRouter::default(),
                    ui_stop,
                },
            );
        });
        let mut selected = || {
            std::iter::from_fn(|| command_rx.try_recv().ok())
                .filter_map(|command| match command {
                    AppCommand::SelectConversation { conversation_id } => Some(conversation_id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let lose_events = |cx: &mut TestAppContext| {
            for _ in 0..8 {
                let _ = events.send(CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Info".into(),
                    message: "Filler".into(),
                });
            }
            cx.run_until_parked();
        };

        let open_chat = Conversation::new("Open");
        let open_id = open_chat.id;
        new_window_tx.send(Some(open_id)).expect("window loop runs");
        cx.run_until_parked();
        let _ = events.send(CoreEvent::ConversationLoaded {
            tree: Box::new(ConversationTree::new(open_chat)),
        });
        cx.run_until_parked();
        assert_eq!(selected(), [open_id]);

        let deleted_id = ConversationId::new();
        let window = cx.windows()[0].downcast::<gpui_kit::base::Root>();
        let view = window
            .expect("root view")
            .read_with(cx, |root, _| {
                root.view().clone().downcast::<ShaleRootView>()
            })
            .expect("window is open")
            .expect("Shale view");
        cx.update(|cx| {
            view.update(cx, |view, _| {
                view.state_mut().pending_conversation_id = Some(deleted_id);
            });
        });

        lose_events(cx);
        assert_eq!(selected(), [deleted_id], "the user's click comes first");

        // The engine's answer to a selection of a deleted chat.
        let _ = events.send(CoreEvent::ConversationDeleted {
            conversation_id: deleted_id,
        });
        cx.run_until_parked();
        assert_eq!(selected(), [open_id], "the skipped chat is reloaded");

        lose_events(cx);
        assert_eq!(selected(), [open_id], "later lags reload the open chat");
        cx.update(|cx| {
            assert_eq!(
                view.read(cx).state().active_conversation_id(),
                Some(open_id)
            );
        });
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
