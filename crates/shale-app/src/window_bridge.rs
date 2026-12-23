//! GPUI window bootstrap, multi-window spawner, and UI-engine event bridge helpers.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, WeakEntity, WindowBounds, WindowOptions, px, size,
};
use shale_app::cli::{
    DbRecoveryNotice, adjust_event_for_secret_status, integrity_check_notification,
    secret_store_status_event,
};
use shale_app::{DeferredHotkeyDaemon, HotkeyEvent, LaunchRequest, hotkey_event_to_core_event};
use shale_core::{AppCommand, ConversationId, CoreEvent, NotificationLevel};
use shale_store::Store;
use shale_store::secrets::{
    DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS, DeferredSecretStore, IntegrityCheckOutcome,
    run_throttled_integrity_check_weak,
};
use shale_ui::{CommandCallback, NewWindowCallback, ShaleRootView, ShaleUiState};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::app_lifecycle::{ShutdownCoordinator, write_bench_ready_file};

/// Maximum number of queued [`CoreEvent`]s applied per UI event-loop wakeup.
const MAX_EVENTS_PER_TICK: usize = 64;

/// Window that answers a forwarded Quick Ask launch, held weakly so it can close.
pub(crate) type QuickAskTarget = (AnyWindowHandle, WeakEntity<ShaleRootView>);

pub(crate) struct SecondaryWindowBridgeConfig {
    pub(crate) event_broadcaster: broadcast::Sender<CoreEvent>,
    pub(crate) new_window_rx: mpsc::UnboundedReceiver<Option<ConversationId>>,
    /// Requests handed over by later `shale` launches on the same database.
    pub(crate) launch_rx: mpsc::UnboundedReceiver<LaunchRequest>,
    /// Resolves once the primary window is open.
    pub(crate) primary_window_rx: oneshot::Receiver<QuickAskTarget>,
    pub(crate) on_command: CommandCallback,
    pub(crate) on_new_window: NewWindowCallback,
    pub(crate) rss_atomic: Arc<AtomicU64>,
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
    pub(crate) primary_window_tx: oneshot::Sender<QuickAskTarget>,
    pub(crate) hotkey_rx: mpsc::UnboundedReceiver<HotkeyEvent>,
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

/// Spawns the listener that opens further windows sharing the single `ShaleEngine` & `Store`,
/// for in-app requests and for launches forwarded by a second `shale` process.
pub(crate) fn spawn_secondary_window_loop(cx: &mut gpui::App, cfg: SecondaryWindowBridgeConfig) {
    let SecondaryWindowBridgeConfig {
        event_broadcaster,
        mut new_window_rx,
        mut launch_rx,
        primary_window_rx,
        on_command,
        on_new_window,
        rss_atomic,
        deferred_secrets,
        ui_stop,
    } = cfg;

    cx.spawn(async move |cx| {
        let mut primary_window_rx = Some(primary_window_rx);
        let mut quick_ask_target: Option<QuickAskTarget> = None;
        // The launch channel is closed when this process runs without the
        // single-instance guard, which must not end in-app window requests.
        let mut launch_open = true;
        loop {
            let (target_conv, launch) = tokio::select! {
                biased;
                () = ui_stop.cancelled() => break,
                req = new_window_rx.recv() => match req {
                    Some(conv_id) => (conv_id, None),
                    None => break,
                },
                req = launch_rx.recv(), if launch_open => match req {
                    Some(request) => (None, Some(request)),
                    None => {
                        launch_open = false;
                        continue;
                    }
                },
            };
            let quick_ask = launch == Some(LaunchRequest::QuickAsk);

            if quick_ask {
                // A launch can arrive before the first window is up: wait for it
                // rather than opening a second one.
                if let Some(primary_opened) = primary_window_rx.take() {
                    quick_ask_target = tokio::select! {
                        biased;
                        () = ui_stop.cancelled() => break,
                        opened = primary_opened => opened.ok(),
                    };
                }
                let answered = quick_ask_target.as_ref().is_some_and(|(window, view)| {
                    window
                        .update(cx, |_, window, cx| {
                            view.update(cx, |v, cx| {
                                v.apply_core_event(CoreEvent::QuickAskTriggered, window, cx);
                            })
                        })
                        .is_ok_and(|updated| updated.is_ok())
                });
                if answered {
                    continue;
                }
                // That window was closed while others stayed open: fall through
                // and open a standalone Quick Ask window.
            }

            let mut win_rx = event_broadcaster.subscribe();
            let win_cmd = Arc::clone(&on_command);
            let win_new_win = Arc::clone(&on_new_window);
            let win_rss = Arc::clone(&rss_atomic);
            let win_secrets = Arc::clone(&deferred_secrets);
            let win_stop = ui_stop.clone();

            let mut win_state = ShaleUiState::default();
            win_state.multi_window_scoped = true;
            win_state.pending_conversation_id = target_conv;
            win_state.perf.rss_mb = rss_bytes_to_mb(win_rss.load(Ordering::Relaxed));

            let open_secondary = cx.update(|cx| {
                let opts = if quick_ask {
                    primary_window_options(true, cx)
                } else {
                    secondary_window_options(cx)
                };
                gpui_kit::open_window(opts, cx, move |window, cx| {
                    cx.new(|cx| {
                        if quick_ask {
                            ShaleRootView::quick_ask_window(win_state, win_cmd, window, cx)
                        } else {
                            ShaleRootView::with_state(win_state, win_cmd, window, cx)
                                .with_new_window_callback(win_new_win)
                        }
                    })
                })
            });

            let Ok((win_handle, win_view)) = open_secondary.await else {
                tracing::warn!("failed to open secondary Shale workspace window");
                continue;
            };

            if quick_ask {
                quick_ask_target = Some((win_handle, win_view.downgrade()));
            }
            if launch.is_some() {
                // The user launched Shale from another application, so this one is
                // in the background and has to come forward itself.
                let _ = win_handle.update(cx, |_, window, cx| {
                    cx.activate(true);
                    window.activate_window();
                });
            }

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
/// throttled SQLite integrity checks, live RSS telemetry, and global hotkeys into it.
pub(crate) fn spawn_primary_window_bridge(cx: &mut gpui::App, cfg: PrimaryWindowBridgeConfig) {
    let PrimaryWindowBridgeConfig {
        quick_ask,
        recovery_notice,
        bench_ready_file,
        on_command,
        on_new_window,
        mut event_rx,
        primary_window_tx,
        mut hotkey_rx,
        deferred_hotkey_inline,
        deferred_secrets,
        rss_atomic,
        integrity_store,
        integrity_db_path,
        shutdown,
    } = cfg;

    let mut initial_state = ShaleUiState::default();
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

    let options = primary_window_options(quick_ask, cx);
    let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
        let view = cx.new(|cx| {
            if quick_ask {
                ShaleRootView::quick_ask_window(initial_state, on_command, window, cx)
            } else {
                ShaleRootView::with_state(initial_state, on_command, window, cx)
                    .with_new_window_callback(on_new_window)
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

        // Forwarded Quick Ask launches activate this window while it is open.
        let _ = primary_window_tx.send((window_handle, view.downgrade()));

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
