//! Entry point for the Shale desktop application.

extern crate gpui_kit as gpui;

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, WeakEntity, WindowBounds, WindowId, WindowOptions, px, size,
};
use shale_app::cli::{
    adjust_event_for_secret_status, integrity_check_notification, open_store_with_recovery,
    secret_store_status_event,
};
use shale_app::{
    CliAction, CliConfig, EngineConfig, EngineHandle, HotkeyDaemon, RssDemandTracker,
    RssTelemetryControl, ShaleEngine, help_text, hotkey_event_to_core_event, parse_args,
    rss_bytes_to_mib, seed_demo_data, version_text,
};
use shale_core::{AppCommand, ConversationId, CoreEvent, NotificationLevel, SecretStore};
use shale_store::Store;
use shale_store::secrets::{
    DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS, DeferredSecretStore, IntegrityCheckCancel,
    IntegrityCheckOutcome, checkpoint_store_wal, run_throttled_integrity_check_weak,
};
use shale_ui::{
    CommandCallback, NewWindowCallback, RssVisibilityCallback, ShaleRootView, ShaleUiState,
    apply_shale_dark, register_keybindings,
};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

/// Maximum number of queued [`CoreEvent`]s applied per UI event-loop wakeup.
const MAX_EVENTS_PER_TICK: usize = 64;

/// Maximum grace period to wait for `run_engine_loop`, active streams, and MCP
/// transports to drain before shutting down the Tokio runtime.
const ENGINE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum wait for Tokio blocking threads during final runtime shutdown.
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Environment variable set by `shale-bench compare` to capture exact first-frame
/// startup readiness without polling window managers or fabricating timers.
const SHALE_BENCH_READY_FILE_ENV: &str = "SHALE_BENCH_READY_FILE";

/// Parses `SHALE_BENCH_READY_FILE`, returning `None` when unset or blank so
/// normal launches incur zero overhead.
fn bench_ready_file_path(value: Option<OsString>) -> Option<PathBuf> {
    let value = value?;
    if value.is_empty() {
        return None;
    }
    if let Some(text) = value.to_str()
        && text.trim().is_empty()
    {
        return None;
    }
    Some(PathBuf::from(value))
}

/// Writes the benchmark readiness sentinel file immediately after the first
/// GPUI window frame is ready.
fn write_bench_ready_file(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension(format!("tmp.{}", std::process::id()));
    if std::fs::write(&tmp_path, b"ready\n").is_ok() && std::fs::rename(&tmp_path, path).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp_path);
    std::fs::write(path, b"ready\n")
}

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
struct RssWindowCoordinator {
    inner: Mutex<RssWindowCoordinatorState>,
}

impl RssWindowCoordinator {
    fn new(control: RssTelemetryControl) -> Arc<Self> {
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

    fn unregister_window(&self, window_id: WindowId) {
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

struct ShutdownResources {
    engine_handle: EngineHandle,
    runtime: Runtime,
    store: Arc<Store>,
}

/// Coordinates idempotent, deterministic shutdown across GPUI window-close,
/// app-quit, and post-`run()` exit paths without abruptly aborting async
/// teardown or skipping the SQLite WAL checkpoint.
struct ShutdownCoordinator {
    ui_stop: CancellationToken,
    integrity_cancel: IntegrityCheckCancel,
    /// Kept separate from [`ShutdownResources`] so [`HotkeyDaemon::shutdown`]
    /// always runs synchronously on the calling (main/UI) thread before
    /// spawning the background `"shale-shutdown"` worker. macOS Carbon
    /// HIToolbox (`UnregisterEventHotKey`, `RemoveEventHandler`) is
    /// main-thread-only and must never run concurrently with Carbon event
    /// dispatch from a background thread.
    hotkey_daemon: Mutex<Option<HotkeyDaemon>>,
    resources: Mutex<Option<ShutdownResources>>,
    finished: (Mutex<bool>, Condvar),
}

impl ShutdownCoordinator {
    fn new(
        engine_handle: EngineHandle,
        hotkey_daemon: HotkeyDaemon,
        runtime: Runtime,
        store: Arc<Store>,
    ) -> Arc<Self> {
        Arc::new(Self {
            ui_stop: CancellationToken::new(),
            integrity_cancel: IntegrityCheckCancel::new(),
            hotkey_daemon: Mutex::new(Some(hotkey_daemon)),
            resources: Mutex::new(Some(ShutdownResources {
                engine_handle,
                runtime,
                store,
            })),
            finished: (Mutex::new(false), Condvar::new()),
        })
    }

    fn ui_stop_token(&self) -> CancellationToken {
        self.ui_stop.clone()
    }

    fn integrity_cancel_handle(&self) -> IntegrityCheckCancel {
        self.integrity_cancel.clone()
    }

    /// Signals UI tasks to stop, shuts down the global hotkey daemon
    /// synchronously on the calling (main/UI) thread, interrupts any in-flight
    /// background SQLite integrity check, and launches clean engine drain +
    /// WAL checkpoint on a dedicated background thread (idempotent).
    fn begin_shutdown(self: &Arc<Self>) {
        self.ui_stop.cancel();
        self.integrity_cancel.cancel();

        // Shut down the global hotkey daemon synchronously on the calling
        // (main) thread BEFORE spawning `"shale-shutdown"` so macOS Carbon
        // HIToolbox teardown is serialized with Carbon event dispatch.
        let taken_hotkey = {
            let mut guard = self.hotkey_daemon.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(mut hotkey_daemon) = taken_hotkey
            && let Err(err) = hotkey_daemon.shutdown()
        {
            tracing::warn!(error = %err, "global hotkey daemon shutdown reported an error");
        }

        let taken = {
            let mut guard = self.resources.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        let Some(resources) = taken else {
            return;
        };

        let pending = Arc::new(Mutex::new(Some(resources)));
        let worker_pending = Arc::clone(&pending);
        let coordinator = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("shale-shutdown".to_owned())
            .spawn(move || {
                if let Some(res) = worker_pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    execute_clean_shutdown(res);
                }
                coordinator.mark_finished();
            });

        if let Err(err) = spawned {
            tracing::warn!(
                error = %err,
                "failed to spawn shutdown worker thread; running teardown inline"
            );
            if let Some(res) = pending.lock().unwrap_or_else(|e| e.into_inner()).take() {
                execute_clean_shutdown(res);
            }
            self.mark_finished();
        }
    }

    /// Blocks until the clean shutdown sequence has finished (bounded safety timeout).
    fn wait_finished(&self) {
        let max_wait = ENGINE_DRAIN_TIMEOUT + RUNTIME_SHUTDOWN_TIMEOUT + Duration::from_secs(1);
        let (lock, cvar) = &self.finished;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = std::time::Instant::now() + max_wait;
        while !*done {
            let now = std::time::Instant::now();
            if now >= deadline {
                tracing::warn!("timed out waiting for shutdown worker to report completion");
                break;
            }
            let (next_done, _) = cvar
                .wait_timeout(done, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            done = next_done;
        }
    }

    /// Starts shutdown (if not already started) and waits for completion.
    fn shutdown_and_wait(self: &Arc<Self>) {
        self.begin_shutdown();
        self.wait_finished();
    }

    fn mark_finished(&self) {
        let (lock, cvar) = &self.finished;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        cvar.notify_all();
    }
}

fn execute_clean_shutdown(resources: ShutdownResources) {
    let ShutdownResources {
        engine_handle,
        runtime,
        store,
    } = resources;

    // 1. Signal engine cancellation and await clean teardown of `run_engine_loop`,
    //    tracked background tasks (imports/exports/refreshes/cost summaries),
    //    active streams, and MCP child processes before checkpointing SQLite.
    let drained = runtime.block_on(async {
        let deadline = tokio::time::Instant::now() + ENGINE_DRAIN_TIMEOUT;
        let _ = tokio::time::timeout(ENGINE_DRAIN_TIMEOUT, engine_handle.shutdown_and_wait()).await;
        loop {
            if Arc::strong_count(&store) <= 1 {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    if !drained {
        tracing::warn!(
            remaining_store_refs = Arc::strong_count(&store),
            "engine tasks did not fully drain within shutdown grace window"
        );
    }

    // 3. Shut down the Tokio runtime cleanly once async teardown has drained.
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);

    // 4. Flush and truncate SQLite WAL frames into the main DB file before exit.
    match checkpoint_store_wal(&store) {
        Ok(report) => {
            tracing::debug!(
                busy = report.busy,
                log_frames = report.log_frames,
                checkpointed_frames = report.checkpointed_frames,
                "completed SQLite WAL checkpoint on shutdown"
            );
        }
        Err(err) => {
            tracing::warn!(error = %err, "SQLite WAL checkpoint on shutdown failed");
        }
    }

    drop(store);
}

fn main() -> ExitCode {
    let cli_action = match parse_args(std::env::args().skip(1)) {
        Ok(action) => action,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    let config = match cli_action {
        CliAction::PrintHelp => {
            print!("{}", help_text());
            return ExitCode::SUCCESS;
        }
        CliAction::PrintVersion => {
            println!("{}", version_text());
            return ExitCode::SUCCESS;
        }
        CliAction::Run(cfg) => cfg,
    };

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    if let Err(err) = run_app(config) {
        eprintln!("shale failed to start: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn run_app(config: CliConfig) -> anyhow::Result<()> {
    // Launch OS keychain availability probe off the UI/startup thread so a
    // locked keychain prompt or slow Secret Service daemon never stalls startup.
    let deferred_secrets = DeferredSecretStore::spawn_probe();
    let secrets: Arc<dyn SecretStore> = Arc::clone(&deferred_secrets) as Arc<dyn SecretStore>;

    let db_path = config.resolved_db_path();
    let opened = open_store_with_recovery(&db_path, Arc::clone(&secrets))?;
    let store = opened.store;
    let recovery_notice = opened.recovery_notice;

    if config.demo_seed {
        let seeded = seed_demo_data(&store)?;
        if seeded > 0 {
            tracing::info!(seeded, "seeded demo conversations into local database");
        }
    }

    let runtime = RuntimeBuilder::new_multi_thread()
        .worker_threads(4)
        .thread_name("shale-engine")
        .enable_all()
        .build()?;

    let engine_cfg = EngineConfig {
        quick_ask_mode: config.quick_ask,
        ..EngineConfig::default()
    };
    let (engine_handle, primary_event_rx) =
        ShaleEngine::spawn_on(runtime.handle(), Arc::clone(&store), secrets, engine_cfg);

    let event_broadcaster = engine_handle.event_broadcaster();
    let cmd_tx = engine_handle.command_sender();
    let on_command: CommandCallback = Arc::new(move |cmd: AppCommand| {
        if let Err(err) = cmd_tx.send(cmd) {
            tracing::warn!(error = %err, "engine command channel closed");
        }
    });

    let (new_window_tx, mut new_window_rx) = mpsc::unbounded_channel::<Option<ConversationId>>();
    let on_new_window: NewWindowCallback = Arc::new(move |conv_id: Option<ConversationId>| {
        if let Err(err) = new_window_tx.send(conv_id) {
            tracing::warn!(error = %err, "new-window channel closed");
        }
    });

    let rss_atomic = engine_handle.rss_bytes_atomic();
    let rss_coordinator = RssWindowCoordinator::new(engine_handle.rss_telemetry_control());
    let mut rss_update_rx = engine_handle.subscribe_rss();
    let quick_ask = config.quick_ask;
    let bench_ready_file = bench_ready_file_path(std::env::var_os(SHALE_BENCH_READY_FILE_ENV));
    let integrity_store = Arc::downgrade(&store);
    let integrity_db_path = db_path;

    // Start the OS global hotkey daemon and register Quick Ask (degrades
    // non-fatally on headless/Wayland/unsupported sessions).
    let (mut hotkey_daemon, mut hotkey_rx) = HotkeyDaemon::with_default_backend();
    let _hotkey_outcome = hotkey_daemon.start_with_quick_ask();

    let shutdown = ShutdownCoordinator::new(engine_handle, hotkey_daemon, runtime, store);
    let app_shutdown = Arc::clone(&shutdown);

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            register_keybindings(cx);
            apply_shale_dark(cx);

            // Trigger clean engine shutdown and app exit immediately when the
            // last window closes (even when idle with no incoming CoreEvents).
            let close_shutdown = Arc::clone(&app_shutdown);
            let close_rss_coordinator = Arc::clone(&rss_coordinator);
            cx.on_window_closed(move |cx, window_id| {
                close_rss_coordinator.unregister_window(window_id);
                if cx.windows().is_empty() {
                    close_shutdown.begin_shutdown();
                    cx.quit();
                }
            })
            .detach();

            // Trigger and await clean engine drain + WAL checkpoint on app quit.
            let quit_shutdown = Arc::clone(&app_shutdown);
            cx.on_app_quit(move |cx| {
                quit_shutdown.begin_shutdown();
                let waiter = Arc::clone(&quit_shutdown);
                cx.background_executor().spawn(async move {
                    waiter.wait_finished();
                })
            })
            .detach();

            // Single watch-driven RSS fan-out task shared across all windows: zero GPUI
            // timers and zero idle wakeups when paused or when RSS remains steady.
            let fanout_coordinator = Arc::clone(&rss_coordinator);
            let fanout_stop = app_shutdown.ui_stop_token();
            cx.spawn(async move |cx| {
                loop {
                    let snapshot = tokio::select! {
                        biased;
                        () = fanout_stop.cancelled() => break,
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
                    let targets = fanout_coordinator.visible_targets();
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
                        fanout_coordinator.remove_slots(&closed_slots);
                    }
                }
            })
            .detach();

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

            let options = if quick_ask {
                WindowOptions {
                    window_bounds: Some(WindowBounds::centered(None, size(px(680.), px(420.)), cx)),
                    window_min_size: Some(size(px(520.), px(140.))),
                    titlebar: None,
                    ..Default::default()
                }
            } else {
                WindowOptions {
                    window_bounds: Some(WindowBounds::centered(
                        None,
                        size(px(1440.), px(900.)),
                        cx,
                    )),
                    window_min_size: Some(size(px(900.), px(600.))),
                    ..TitleBar::window_options()
                }
            };

            let primary_on_command = Arc::clone(&on_command);
            let primary_on_new_window = Arc::clone(&on_new_window);
            let primary_rss_slot = (!quick_ask).then(|| rss_coordinator.allocate_slot());
            let primary_rss_cb =
                primary_rss_slot.map(|slot| rss_coordinator.visibility_callback(slot));
            let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
                let view = cx.new(|cx| {
                    if quick_ask {
                        ShaleRootView::quick_ask_window(
                            initial_state,
                            primary_on_command,
                            window,
                            cx,
                        )
                    } else {
                        let view =
                            ShaleRootView::with_state(initial_state, primary_on_command, window, cx)
                                .with_new_window_callback(primary_on_new_window);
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

            // Secondary workspace window spawner sharing the single ShaleEngine & Store.
            let secondary_broadcaster = event_broadcaster.clone();
            let secondary_on_command = Arc::clone(&on_command);
            let secondary_on_new_window = Arc::clone(&on_new_window);
            let secondary_rss = Arc::clone(&rss_atomic);
            let secondary_rss_coordinator = Arc::clone(&rss_coordinator);
            let secondary_secrets = Arc::clone(&deferred_secrets);
            let secondary_stop = app_shutdown.ui_stop_token();
            cx.spawn(async move |cx| {
                loop {
                    let target_conv = tokio::select! {
                        biased;
                        () = secondary_stop.cancelled() => break,
                        req = new_window_rx.recv() => match req {
                            Some(conv_id) => conv_id,
                            None => break,
                        },
                    };

                    let mut win_rx = secondary_broadcaster.subscribe();
                    let win_cmd = Arc::clone(&secondary_on_command);
                    let win_new_win = Arc::clone(&secondary_on_new_window);
                    let win_rss = Arc::clone(&secondary_rss);
                    let win_secrets = Arc::clone(&secondary_secrets);
                    let win_stop = secondary_stop.clone();

                    let mut win_state = ShaleUiState::default();
                    win_state.multi_window_scoped = true;
                    win_state.pending_conversation_id = target_conv;
                    win_state.perf.rss_mb = rss_bytes_to_mib(win_rss.load(Ordering::Relaxed));

                    let sec_rss_slot = secondary_rss_coordinator.allocate_slot();
                    let sec_rss_cb = secondary_rss_coordinator.visibility_callback(sec_rss_slot);
                    let open_secondary = cx.update(|cx| {
                        let opts = WindowOptions {
                            window_bounds: Some(WindowBounds::centered(
                                None,
                                size(px(1360.), px(860.)),
                                cx,
                            )),
                            window_min_size: Some(size(px(900.), px(600.))),
                            ..TitleBar::window_options()
                        };
                        gpui_kit::open_window(opts, cx, move |window, cx| {
                            cx.new(|cx| {
                                ShaleRootView::with_state(win_state, win_cmd, window, cx)
                                    .with_new_window_callback(win_new_win)
                                    .with_rss_visibility_callback(sec_rss_cb)
                            })
                        })
                    });

                    let Ok((win_handle, win_view)) = open_secondary.await else {
                        secondary_rss_coordinator.remove_slots(&[sec_rss_slot]);
                        tracing::warn!("failed to open secondary Shale workspace window");
                        continue;
                    };

                    secondary_rss_coordinator.attach_window(
                        sec_rss_slot,
                        win_handle,
                        win_view.downgrade(),
                    );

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
                    (secondary_on_command)(AppCommand::SyncWindowState);
                    if let Some(conv_id) = target_conv {
                        (secondary_on_command)(AppCommand::SelectConversation {
                            conversation_id: conv_id,
                        });
                    }

                    // Per-window broadcast CoreEvent consumer.
                    let resync_cmd = Arc::clone(&secondary_on_command);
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
                                            lagged_skipped =
                                                lagged_skipped.saturating_add(skipped);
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
                                            let ev = adjust_event_for_secret_status(
                                                ev,
                                                secret_status.as_ref(),
                                            );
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

            // Bridge CoreEvents and off-thread keychain probe status into the primary
            // ShaleRootView without blocking the UI thread.
            let bridge_shutdown = Arc::clone(&app_shutdown);
            let primary_rss_coordinator = Arc::clone(&rss_coordinator);
            let mut event_rx = primary_event_rx;
            cx.spawn(async move |cx| {
                let (window_handle, view) = match open_task.await {
                    Ok(pair) => pair,
                    Err(err) => {
                        if let Some(slot) = primary_rss_slot {
                            primary_rss_coordinator.remove_slots(&[slot]);
                        }
                        tracing::error!(error = %err, "failed to open Shale window");
                        bridge_shutdown.begin_shutdown();
                        cx.update(|cx| cx.quit());
                        return;
                    }
                };

                if let Some(slot) = primary_rss_slot {
                    primary_rss_coordinator.attach_window(slot, window_handle, view.downgrade());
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
                let integrity_stop = bridge_shutdown.ui_stop_token();
                let integrity_cancel = bridge_shutdown.integrity_cancel_handle();
                cx.spawn(async move |cx| {
                    let cancelled = tokio::select! {
                        biased;
                        () = integrity_stop.cancelled() => true,
                        () = cx.background_executor().timer(Duration::from_secs(2)) => false,
                    };
                    if cancelled || integrity_stop.is_cancelled() || integrity_cancel.is_cancelled()
                    {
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
                            if let Some(event) =
                                integrity_check_notification(&integrity_db_path, &outcome)
                            {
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
                let hotkey_stop = bridge_shutdown.ui_stop_token();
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
                let bridge_stop = bridge_shutdown.ui_stop_token();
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
        });

    // Guarantee engine drain and SQLite WAL checkpoint complete cleanly before
    // process exit even if GPUI's short on_app_quit grace timeout elapsed first.
    shutdown.shutdown_and_wait();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shale_store::MemorySecretStore;

    #[test]
    fn shutdown_coordinator_is_idempotent_and_checkpoints_wal() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("shutdown_coord.db");
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let opened = open_store_with_recovery(&db_path, Arc::clone(&secrets))?;
        let store = opened.store;

        // Write a conversation so WAL frames are generated before shutdown.
        let conv = shale_core::Conversation::new("Shutdown Test");
        store.create_conversation(&conv)?;

        let runtime = RuntimeBuilder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let engine_cfg = EngineConfig {
            auto_detect_local: false,
            rss_poll_interval: Duration::from_secs(60),
            ..EngineConfig::default()
        };
        let (handle, _event_rx) =
            ShaleEngine::spawn_on(runtime.handle(), Arc::clone(&store), secrets, engine_cfg);

        let (mock_backend, controller) =
            shale_app::MockHotkeyBackend::new(shale_app::Platform::Linux);
        let (mut hotkey_daemon, _hotkey_rx) = HotkeyDaemon::new(Box::new(mock_backend));
        hotkey_daemon.start_with_quick_ask();
        assert_eq!(controller.active_bindings().len(), 1);
        assert_eq!(controller.stopped_count(), 0);

        let coord = ShutdownCoordinator::new(handle, hotkey_daemon, runtime, store);
        let ui_stop = coord.ui_stop_token();
        assert!(!ui_stop.is_cancelled());

        // Calling shutdown multiple times must be safe and idempotent.
        coord.shutdown_and_wait();
        coord.shutdown_and_wait();
        assert!(ui_stop.is_cancelled());
        assert_eq!(controller.stopped_count(), 1);
        assert!(controller.active_bindings().is_empty());

        // Reopen database and confirm conversation survived clean WAL checkpoint.
        let reopened_store = Store::open(&db_path, Arc::new(MemorySecretStore::new()))?;
        assert!(reopened_store.conversation_exists(conv.id)?);
        Ok(())
    }

    #[test]
    fn shutdown_coordinator_stops_hotkey_daemon_synchronously_on_caller_thread()
    -> anyhow::Result<()> {
        use shale_app::hotkey::{
            BackendAvailability, BackendKind, HotkeyBackend, HotkeyError, HotkeyEventSink,
            Platform, RegisteredShortcut, ShortcutBinding,
        };

        struct ThreadRecordingBackend {
            stop_threads: Arc<Mutex<Vec<thread::ThreadId>>>,
        }

        impl HotkeyBackend for ThreadRecordingBackend {
            fn kind(&self) -> BackendKind {
                BackendKind::Mock
            }

            fn platform(&self) -> Platform {
                Platform::MacOs
            }

            fn availability(&self) -> BackendAvailability {
                BackendAvailability::Available
            }

            fn start(&mut self, _sink: HotkeyEventSink) -> Result<(), HotkeyError> {
                Ok(())
            }

            fn register(
                &mut self,
                binding: &ShortcutBinding,
            ) -> Result<RegisteredShortcut, HotkeyError> {
                Ok(RegisteredShortcut {
                    id: binding.id.clone(),
                    action: binding.action.clone(),
                    requested: binding.shortcut,
                    effective: binding.shortcut.normalize_for_platform(Platform::MacOs),
                    description: binding.description.clone(),
                    backend: BackendKind::Mock,
                    portal_trigger_description: None,
                })
            }

            fn unregister(&mut self, _id: &str) -> Result<(), HotkeyError> {
                Ok(())
            }

            fn active_bindings(&self) -> Vec<RegisteredShortcut> {
                Vec::new()
            }

            fn stop(&mut self) -> Result<(), HotkeyError> {
                self.stop_threads
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(thread::current().id());
                Ok(())
            }
        }

        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("shutdown_hotkey_thread.db");
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let opened = open_store_with_recovery(&db_path, Arc::clone(&secrets))?;
        let store = opened.store;

        let runtime = RuntimeBuilder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let engine_cfg = EngineConfig {
            auto_detect_local: false,
            rss_poll_interval: Duration::from_secs(60),
            ..EngineConfig::default()
        };
        let (handle, _event_rx) =
            ShaleEngine::spawn_on(runtime.handle(), Arc::clone(&store), secrets, engine_cfg);

        let stop_threads = Arc::new(Mutex::new(Vec::new()));
        let (mut hotkey_daemon, _hotkey_rx) = HotkeyDaemon::new(Box::new(ThreadRecordingBackend {
            stop_threads: Arc::clone(&stop_threads),
        }));
        hotkey_daemon.start_with_quick_ask();

        let coord = ShutdownCoordinator::new(handle, hotkey_daemon, runtime, store);
        let caller_tid = thread::current().id();

        // begin_shutdown() must stop the hotkey daemon synchronously on the caller thread
        // BEFORE returning (not on the background "shale-shutdown" thread).
        coord.begin_shutdown();
        {
            let recorded = stop_threads.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(recorded.as_slice(), &[caller_tid]);
        }

        // Subsequent wait/shutdown calls must remain idempotent.
        coord.shutdown_and_wait();
        {
            let recorded = stop_threads.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(recorded.as_slice(), &[caller_tid]);
        }
        Ok(())
    }

    #[test]
    fn bench_ready_file_path_ignores_unset_and_blank_values() {
        assert_eq!(bench_ready_file_path(None), None);
        assert_eq!(bench_ready_file_path(Some(OsString::new())), None);
        assert_eq!(bench_ready_file_path(Some(OsString::from("   \t\n"))), None);
        assert_eq!(
            bench_ready_file_path(Some(OsString::from("/tmp/shale_ready.flag"))),
            Some(PathBuf::from("/tmp/shale_ready.flag"))
        );
    }

    #[test]
    fn write_bench_ready_file_creates_parent_dirs_and_sentinel() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let sentinel = dir.path().join("nested").join("bench").join("ready.flag");
        assert!(!sentinel.exists());

        write_bench_ready_file(&sentinel)?;

        let contents = std::fs::read_to_string(&sentinel)?;
        assert_eq!(contents, "ready\n");
        Ok(())
    }
}
