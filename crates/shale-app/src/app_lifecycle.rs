//! Application shutdown coordination and benchmark readiness sentinel helpers.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use gpui::App;
use shale_app::{DeferredHotkeyDaemon, EngineHandle, save_preference_changes_after_shutdown};
use shale_core::PreferenceChange;
use shale_store::Store;
use shale_store::secrets::{IntegrityCheckCancel, checkpoint_store_wal};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

use crate::hotkey_router::HotkeyWindowRouter;
use crate::session::SessionRecorder;

/// Maximum grace period to wait for `run_engine_loop`, active streams, and MCP
/// transports to drain before shutting down the Tokio runtime.
const ENGINE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum wait for Tokio blocking threads during final runtime shutdown.
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum grace period to wait for an in-flight background global hotkey
/// startup thread to settle and unregister cleanly during shutdown.
const HOTKEY_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Longest the UI thread blocks in the GPUI quit callback while the engine drains.
///
/// Covers [`ENGINE_DRAIN_TIMEOUT`] plus [`RUNTIME_SHUTDOWN_TIMEOUT`] and leaves
/// room for the WAL checkpoint, while staying under the roughly 5 s Windows
/// allows an application to handle `WM_ENDSESSION` before killing it. Only the
/// hotkey thread join, which runs after all data is persisted, can exceed it.
const QUIT_CALLBACK_DRAIN_TIMEOUT: Duration = Duration::from_millis(4_500);

/// Extra time for the shutdown worker to report that it has finished.
const SHUTDOWN_REPORT_MARGIN: Duration = Duration::from_secs(1);

/// Longest a shutdown that is making progress can take: the wait in the quit
/// callback, then the one in [`ShutdownCoordinator::wait_finished`] after GPUI's
/// event loop has returned.
#[cfg(unix)]
pub(crate) const LONGEST_CLEAN_SHUTDOWN_MILLIS: u128 = QUIT_CALLBACK_DRAIN_TIMEOUT.as_millis()
    + ENGINE_DRAIN_TIMEOUT.as_millis()
    + RUNTIME_SHUTDOWN_TIMEOUT.as_millis()
    + HOTKEY_SHUTDOWN_TIMEOUT.as_millis()
    + SHUTDOWN_REPORT_MARGIN.as_millis();

/// Environment variable set by `shale-bench compare` to capture exact first-frame
/// startup readiness without polling window managers or fabricating timers.
pub(crate) const SHALE_BENCH_READY_FILE_ENV: &str = "SHALE_BENCH_READY_FILE";

/// Parses `SHALE_BENCH_READY_FILE`, returning `None` when unset or blank so
/// normal launches incur zero overhead.
pub(crate) fn bench_ready_file_path(value: Option<OsString>) -> Option<PathBuf> {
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
pub(crate) fn write_bench_ready_file(path: &Path) -> std::io::Result<()> {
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

struct ShutdownResources {
    engine_handle: EngineHandle,
    hotkey_daemon: Arc<DeferredHotkeyDaemon>,
    hotkey_shutdown_timeout: Duration,
    runtime: Runtime,
    store: Arc<Store>,
}

/// Coordinates idempotent, deterministic shutdown across GPUI window-close,
/// app-quit, and post-`run()` exit paths without abruptly aborting async
/// teardown or skipping the SQLite WAL checkpoint.
pub(crate) struct ShutdownCoordinator {
    ui_stop: CancellationToken,
    integrity_cancel: IntegrityCheckCancel,
    /// Shared with [`ShutdownResources`] so synchronous teardown of an
    /// already-ready [`DeferredHotkeyDaemon`] always runs on the calling
    /// (main/UI) thread before spawning the background `"shale-shutdown"`
    /// worker (macOS Carbon HIToolbox `UnregisterEventHotKey` /
    /// `RemoveEventHandler` are main-thread-only), while any still-in-flight
    /// background startup is signaled non-blockingly and drained/joined by
    /// `"shale-shutdown"`.
    hotkey_daemon: Arc<DeferredHotkeyDaemon>,
    hotkey_shutdown_timeout: Duration,
    resources: Mutex<Option<ShutdownResources>>,
    session: OnceLock<Arc<SessionRecorder>>,
    finished: (Mutex<bool>, Condvar),
}

impl ShutdownCoordinator {
    pub(crate) fn new(
        engine_handle: EngineHandle,
        hotkey_daemon: Arc<DeferredHotkeyDaemon>,
        runtime: Runtime,
        store: Arc<Store>,
    ) -> Arc<Self> {
        Self::with_hotkey_timeout(
            engine_handle,
            hotkey_daemon,
            HOTKEY_SHUTDOWN_TIMEOUT,
            runtime,
            store,
        )
    }

    pub(crate) fn with_hotkey_timeout(
        engine_handle: EngineHandle,
        hotkey_daemon: Arc<DeferredHotkeyDaemon>,
        hotkey_shutdown_timeout: Duration,
        runtime: Runtime,
        store: Arc<Store>,
    ) -> Arc<Self> {
        Arc::new(Self {
            ui_stop: CancellationToken::new(),
            integrity_cancel: IntegrityCheckCancel::new(),
            hotkey_daemon: Arc::clone(&hotkey_daemon),
            hotkey_shutdown_timeout,
            resources: Mutex::new(Some(ShutdownResources {
                engine_handle,
                hotkey_daemon,
                hotkey_shutdown_timeout,
                runtime,
                store,
            })),
            session: OnceLock::new(),
            finished: (Mutex::new(false), Condvar::new()),
        })
    }

    /// Saves the window session of `recorder` as the first step of shutdown.
    pub(crate) fn save_on_shutdown(&self, recorder: Arc<SessionRecorder>) {
        let _ = self.session.set(recorder);
    }

    fn save_session(&self) {
        if let Some(session) = self.session.get() {
            session.save_at_quit();
        }
    }

    pub(crate) fn ui_stop_token(&self) -> CancellationToken {
        self.ui_stop.clone()
    }

    pub(crate) fn integrity_cancel_handle(&self) -> IntegrityCheckCancel {
        self.integrity_cancel.clone()
    }

    /// Signals UI tasks to stop, shuts down any ready global hotkey daemon
    /// synchronously on the calling (main/UI) thread (or marks in-flight
    /// deferred startup for immediate teardown), interrupts any in-flight
    /// background SQLite integrity check, and launches clean engine drain +
    /// WAL checkpoint + hotkey thread join on a dedicated background thread
    /// (idempotent).
    ///
    /// The background thread also writes `unsaved_changes` to the stored preferences. The
    /// engine drops queued commands once it stops, so sending them to it would lose them.
    /// Only the changes of the first call count.
    pub(crate) fn begin_shutdown(self: &Arc<Self>, unsaved_changes: Vec<PreferenceChange>) {
        self.ui_stop.cancel();
        self.integrity_cancel.cancel();

        // Shut down an already-ready global hotkey daemon synchronously on the
        // calling (main) thread BEFORE spawning `"shale-shutdown"` so macOS
        // Carbon HIToolbox teardown is serialized with Carbon event dispatch.
        // If background hotkey startup is still in flight, this marks shutdown
        // non-blockingly so the init thread unregisters cleanly on completion
        // and `"shale-shutdown"` waits/joins it within its grace timeout.
        if let Err(err) = self.hotkey_daemon.request_shutdown() {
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
        let unsaved_changes = Arc::new(unsaved_changes);
        let worker_changes = Arc::clone(&unsaved_changes);
        let coordinator = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("shale-shutdown".to_owned())
            .spawn(move || {
                if let Some(res) = worker_pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    coordinator.save_session();
                    execute_clean_shutdown(res, &worker_changes);
                }
                coordinator.mark_finished();
            });

        if let Err(err) = spawned {
            tracing::warn!(
                error = %err,
                "failed to spawn shutdown worker thread; running teardown inline"
            );
            if let Some(res) = pending.lock().unwrap_or_else(|e| e.into_inner()).take() {
                self.save_session();
                execute_clean_shutdown(res, &unsaved_changes);
            }
            self.mark_finished();
        }
    }

    /// Blocks until the clean shutdown sequence has finished (bounded safety timeout).
    pub(crate) fn wait_finished(&self) {
        self.wait_finished_for(
            ENGINE_DRAIN_TIMEOUT
                + RUNTIME_SHUTDOWN_TIMEOUT
                + self.hotkey_shutdown_timeout
                + SHUTDOWN_REPORT_MARGIN,
        );
    }

    /// Blocks until the clean shutdown sequence has finished or `max_wait` elapses.
    fn wait_finished_for(&self, max_wait: Duration) {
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
    pub(crate) fn shutdown_and_wait(self: &Arc<Self>) {
        self.begin_shutdown(Vec::new());
        self.wait_finished();
    }

    fn mark_finished(&self) {
        let (lock, cvar) = &self.finished;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        cvar.notify_all();
    }
}

/// Registers the GPUI hooks that drain the engine when the last window closes
/// or the application quits, and save the edits still waiting in the `windows`.
pub(crate) fn install_quit_hooks(
    cx: &mut App,
    shutdown: &Arc<ShutdownCoordinator>,
    windows: &HotkeyWindowRouter,
) {
    // Trigger clean engine shutdown and app exit immediately when the
    // last window closes (even when idle with no incoming CoreEvents).
    let close_shutdown = Arc::clone(shutdown);
    let close_windows = windows.clone();
    cx.on_window_closed(move |cx, _window_id| {
        if cx.windows().is_empty() {
            // GPUI drops the closed window, and with it the view, only after this callback.
            let unsaved = close_windows.unsaved_preference_changes(cx);
            // Deferred, so that the closed window has reported its unsent text and its open rating
            // note by then, whether
            // from its own close handler or when its view was dropped.
            let shutdown = Arc::clone(&close_shutdown);
            cx.defer(move |cx| {
                shale_ui::flush_composer_drafts(cx);
                shale_ui::save_open_rating_notes(cx);
                shutdown.begin_shutdown(unsaved);
                cx.quit();
            });
        }
    })
    .detach();

    // The drain must finish inside this callback, not in the future it returns.
    // GPUI polls that future for only 200 ms, and then `applicationWillTerminate:`
    // on macOS and `WM_ENDSESSION` on Windows call `exit()` without returning
    // from `Application::run`. The callback itself has no deadline on any
    // platform, and by now the application is quitting, so blocking the UI
    // thread for the bounded drain costs no interactivity.
    let quit_shutdown = Arc::clone(shutdown);
    let quit_windows = windows.clone();
    cx.on_app_quit(move |cx| {
        shale_ui::flush_composer_drafts(cx);
        shale_ui::save_open_rating_notes(cx);
        quit_shutdown.begin_shutdown(quit_windows.unsaved_preference_changes(cx));
        quit_shutdown.wait_finished_for(QUIT_CALLBACK_DRAIN_TIMEOUT);
        std::future::ready(())
    })
    .detach();
}

/// Quits the application cleanly once `watcher` reports a termination signal.
#[cfg(unix)]
pub(crate) fn quit_on_termination_signal(
    cx: &mut App,
    shutdown: &Arc<ShutdownCoordinator>,
    windows: &HotkeyWindowRouter,
    watcher: crate::termination_signals::TerminationSignalReceiver,
) {
    let shutdown = Arc::clone(shutdown);
    let windows = windows.clone();
    cx.spawn(async move |cx| {
        // An error means the watcher thread is gone, so no signal will arrive.
        if watcher.await.is_ok() {
            cx.update(shale_ui::save_open_rating_notes);
            // `begin_shutdown` must run here, on the main thread, because macOS
            // hotkey teardown is main-thread-only.
            cx.update(|cx| {
                shale_ui::flush_composer_drafts(cx);
                shutdown.begin_shutdown(windows.unsaved_preference_changes(cx));
                cx.quit();
            });
        }
    })
    .detach();
}

/// Quits the application cleanly once a newer Shale launch requests takeover.
pub(crate) fn quit_on_upgrade_request(
    cx: &mut App,
    shutdown: &Arc<ShutdownCoordinator>,
    windows: &HotkeyWindowRouter,
    quit_requested: CancellationToken,
) {
    let shutdown = Arc::clone(shutdown);
    let ui_stop = shutdown.ui_stop_token();
    let windows = windows.clone();
    cx.spawn(async move |cx| {
        let requested = tokio::select! {
            biased;
            () = ui_stop.cancelled() => false,
            () = quit_requested.cancelled() => true,
        };
        if requested {
            cx.update(shale_ui::save_open_rating_notes);
            cx.update(|cx| {
                shale_ui::flush_composer_drafts(cx);
                shutdown.begin_shutdown(windows.unsaved_preference_changes(cx));
                cx.quit();
            });
        }
    })
    .detach();
}

fn execute_clean_shutdown(resources: ShutdownResources, unsaved_changes: &[PreferenceChange]) {
    let ShutdownResources {
        engine_handle,
        hotkey_daemon,
        hotkey_shutdown_timeout,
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

    // 2. Shut down the Tokio runtime cleanly once async teardown has drained.
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);

    // 3. Save the edits the engine did not get to, now that it no longer writes itself.
    if let Err(err) = save_preference_changes_after_shutdown(&store, unsaved_changes) {
        tracing::error!(error = %err, "failed to save the last preference changes on shutdown");
    }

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

    // 5. Drain and join any background global hotkey startup thread within a
    //    bounded grace window (after engine drain and WAL checkpoint so an
    //    unresponsive Wayland portal never delays data persistence).
    if !hotkey_daemon.wait_shutdown(hotkey_shutdown_timeout) {
        tracing::warn!(
            timeout_ms = hotkey_shutdown_timeout.as_millis(),
            "in-flight global hotkey startup did not settle within shutdown grace window"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext, WeakEntity, WindowOptions};
    use shale_app::cli::open_store_with_recovery;
    use shale_app::{EngineConfig, HotkeyDaemon, ShaleEngine};
    use shale_core::{
        AppCommand, AppPreferences, ConversationId, ModelParams, ProviderKind, Role, SecretStore,
    };
    use shale_store::MemorySecretStore;
    use shale_ui::{CommandCallback, ShaleRootView, ShaleUiState};
    use tokio::runtime::Builder as RuntimeBuilder;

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
        let outcome = hotkey_daemon.start_with_quick_ask();
        assert_eq!(controller.active_bindings().len(), 1);
        assert_eq!(controller.stopped_count(), 0);

        let deferred_hotkey = DeferredHotkeyDaemon::from_started(hotkey_daemon, outcome);
        let coord = ShutdownCoordinator::new(handle, deferred_hotkey, runtime, store);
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
        let outcome = hotkey_daemon.start_with_quick_ask();

        let deferred_hotkey = DeferredHotkeyDaemon::from_started(hotkey_daemon, outcome);
        let coord = ShutdownCoordinator::new(handle, deferred_hotkey, runtime, store);
        let caller_tid = thread::current().id();

        // begin_shutdown() must stop the hotkey daemon synchronously on the caller thread
        // BEFORE returning (not on the background "shale-shutdown" thread).
        coord.begin_shutdown(Vec::new());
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
    fn shutdown_coordinator_drains_in_flight_deferred_hotkey_startup_cleanly() -> anyhow::Result<()>
    {
        use std::sync::mpsc as std_mpsc;

        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("shutdown_in_flight_hotkey.db");
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let opened = open_store_with_recovery(&db_path, Arc::clone(&secrets))?;
        let store = opened.store;

        let conv = shale_core::Conversation::new("In-Flight Hotkey Test");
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

        let (entered_tx, entered_rx) = std_mpsc::channel::<()>();
        let (release_tx, release_rx) = std_mpsc::channel::<()>();
        let (mock_backend, controller) =
            shale_app::MockHotkeyBackend::new(shale_app::Platform::Linux);

        let start_elapsed = std::time::Instant::now();
        let (deferred_hotkey, _hotkey_rx) = DeferredHotkeyDaemon::spawn_with_factory(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Box::new(mock_backend)
        });
        // Cold-start path must return immediately without waiting on backend setup.
        assert!(start_elapsed.elapsed() < Duration::from_millis(100));

        // Confirm background hotkey startup thread is actively in flight.
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("background hotkey init thread should enter factory");
        assert!(!deferred_hotkey.is_ready());

        let coord = ShutdownCoordinator::new(handle, Arc::clone(&deferred_hotkey), runtime, store);

        // begin_shutdown() must NOT block the caller/UI thread while startup is in flight.
        let begin_start = std::time::Instant::now();
        coord.begin_shutdown(Vec::new());
        assert!(begin_start.elapsed() < Duration::from_millis(100));

        // Unblock the slow startup; the background init thread must immediately tear
        // down the newly started daemon and settle cleanly before wait_finished returns.
        release_tx.send(()).expect("unblock slow hotkey factory");
        coord.wait_finished();

        assert!(deferred_hotkey.is_stopped());
        assert_eq!(controller.stopped_count(), 1);
        assert!(controller.active_bindings().is_empty());

        let reopened_store = Store::open(&db_path, Arc::new(MemorySecretStore::new()))?;
        assert!(reopened_store.conversation_exists(conv.id)?);
        Ok(())
    }

    #[test]
    fn shutdown_coordinator_bounds_wait_when_hotkey_startup_stalls() -> anyhow::Result<()> {
        use std::sync::mpsc as std_mpsc;

        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("shutdown_stalled_hotkey.db");
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let opened = open_store_with_recovery(&db_path, Arc::clone(&secrets))?;
        let store = opened.store;

        let conv = shale_core::Conversation::new("Stalled Hotkey Test");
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

        let (entered_tx, entered_rx) = std_mpsc::channel::<()>();
        let (release_tx, release_rx) = std_mpsc::channel::<()>();
        let (mock_backend, controller) =
            shale_app::MockHotkeyBackend::new(shale_app::Platform::Linux);

        let (deferred_hotkey, _hotkey_rx) = DeferredHotkeyDaemon::spawn_with_factory(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Box::new(mock_backend)
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("background hotkey init thread should enter factory");

        let coord = ShutdownCoordinator::with_hotkey_timeout(
            handle,
            Arc::clone(&deferred_hotkey),
            Duration::from_millis(80),
            runtime,
            store,
        );

        let shutdown_start = std::time::Instant::now();
        coord.shutdown_and_wait();
        let elapsed = shutdown_start.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "stalled hotkey startup must not hang shutdown indefinitely (elapsed={elapsed:?})"
        );

        // SQLite WAL checkpoint still completed even while hotkey startup was stalled.
        let reopened_store = Store::open(&db_path, Arc::new(MemorySecretStore::new()))?;
        assert!(reopened_store.conversation_exists(conv.id)?);

        // Release stalled test thread and verify it still cleans up and joins cleanly.
        let _ = release_tx.send(());
        assert!(deferred_hotkey.wait_shutdown(Duration::from_secs(2)));
        assert_eq!(controller.stopped_count(), 1);
        assert!(controller.active_bindings().is_empty());
        Ok(())
    }

    /// GPUI stops waiting for quit futures after 200 ms, and on macOS and at a
    /// Windows session end the process exits right after that. The engine must
    /// therefore be drained and the WAL truncated before GPUI polls those futures.
    #[test]
    fn app_quit_callback_blocks_until_a_slow_drain_truncated_the_wal() -> anyhow::Result<()> {
        const DRAIN_DELAY: Duration = Duration::from_millis(700);

        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("quit_drain.db");
        let wal_path = dir.path().join("quit_drain.db-wal");
        let (coord, store) = coordinator_for_quit_test(&db_path)?;
        store.create_conversation(&shale_core::Conversation::new("Quit Drain Test"))?;
        assert!(std::fs::metadata(&wal_path)?.len() > 0);

        // The drain waits for every other store reference before it checkpoints,
        // so holding one stands for a stream or MCP server that is slow to stop.
        let cx = gpui::TestAppContext::single();
        let wal_len_after_hook = Arc::new(Mutex::new(None));
        cx.update(|cx| {
            install_quit_hooks(cx, &coord, &HotkeyWindowRouter::default());
            // GPUI calls quit callbacks in order and polls their futures only
            // afterwards, so this sees what the hook did before the time limit.
            // The test executor has no time limit of its own to run into.
            let recorded = Arc::clone(&wal_len_after_hook);
            let wal_path = wal_path.clone();
            cx.on_app_quit(move |_cx| {
                let wal_len = std::fs::metadata(&wal_path).map_or(0, |meta| meta.len());
                *recorded.lock().unwrap_or_else(|e| e.into_inner()) = Some(wal_len);
                std::future::ready(())
            })
            .detach();
        });
        let ui_stop = coord.ui_stop_token();
        let slow_task = thread::spawn(move || {
            while !ui_stop.is_cancelled() {
                thread::sleep(Duration::from_millis(5));
            }
            thread::sleep(DRAIN_DELAY);
            drop(store);
        });

        let quit_started = std::time::Instant::now();
        cx.quit();
        let elapsed = quit_started.elapsed();

        slow_task.join().expect("slow task");
        coord.wait_finished();
        assert_eq!(
            *wal_len_after_hook.lock().unwrap_or_else(|e| e.into_inner()),
            Some(0),
            "WAL was not truncated when the quit callback returned"
        );
        assert!(elapsed >= DRAIN_DELAY);
        assert!(elapsed < QUIT_CALLBACK_DRAIN_TIMEOUT);
        Ok(())
    }

    /// The last part of a database compaction makes writes wait. Quitting then
    /// must save the first message of a new chat and the one queued behind it.
    #[test]
    fn messages_waiting_for_the_database_are_saved_when_quitting() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("quit_messages.db");
        let (coord, store) = coordinator_for_quit_test(&db_path)?;
        drop(store);
        let blocker = rusqlite::Connection::open(&db_path)?;
        blocker.busy_timeout(Duration::from_secs(5))?;
        blocker.execute_batch("BEGIN IMMEDIATE;")?;

        // Let the engine loop start before the messages are sent.
        thread::sleep(Duration::from_millis(300));
        let conversation_id = ConversationId::new();
        {
            let resources = coord.resources.lock().unwrap_or_else(|e| e.into_inner());
            let engine = &resources.as_ref().expect("not shut down").engine_handle;
            engine.send(AppCommand::StartConversation {
                folder_id: None,
                selection: None,
                request_id: None,
                conversation_id,
                title: None,
                preset_id: shale_core::ActivePreset::None,
                content: "first message".to_owned(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::OpenAi,
                model_id: "test-model".to_owned(),
                params: ModelParams::default(),
                use_knowledge: false,
                knowledge_overrides: Default::default(),
            })?;
            engine.send(AppCommand::SendMessage {
                conversation_id,
                parent_id: None,
                content: "second message".to_owned(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::OpenAi,
                model_id: "test-model".to_owned(),
                params: ModelParams::default(),
                use_knowledge: false,
                preset_id: shale_core::ActivePreset::None,
            })?;
        }
        // The engine may not even have taken the commands from its channel yet.
        coord.begin_shutdown(Vec::new());
        thread::sleep(Duration::from_millis(500));
        blocker.execute_batch("COMMIT;")?;
        drop(blocker);
        coord.wait_finished();

        let reopened = Store::open(&db_path, Arc::new(MemorySecretStore::new()))?;
        let tree = reopened.load_tree(conversation_id)?;
        let leaf = tree.conversation().active_leaf.expect("active leaf");
        let sent: Vec<&str> = tree
            .active_path(leaf)
            .into_iter()
            .filter(|message| message.role == Role::User)
            .map(|message| message.content.as_str())
            .collect();
        assert_eq!(sent, ["first message", "second message"]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn termination_signal_starts_shutdown_on_the_main_thread() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (coord, store) = coordinator_for_quit_test(&dir.path().join("signal_quit.db"))?;
        drop(store);
        let ui_stop = coord.ui_stop_token();

        let cx = gpui::TestAppContext::single();
        let (signal_tx, signal_rx) = tokio::sync::oneshot::channel();
        cx.update(|cx| {
            install_quit_hooks(cx, &coord, &HotkeyWindowRouter::default());
            quit_on_termination_signal(cx, &coord, &HotkeyWindowRouter::default(), signal_rx);
        });
        cx.run_until_parked();
        assert!(!ui_stop.is_cancelled());

        signal_tx.send(()).expect("signal receiver is alive");
        cx.run_until_parked();
        assert!(ui_stop.is_cancelled());

        cx.quit();
        Ok(())
    }

    /// Windows of an app that is about to quit, with the production quit hooks. Their commands
    /// go nowhere, like those that an engine still has queued when it stops.
    struct QuittingApp {
        cx: TestAppContext,
        windows: HotkeyWindowRouter,
        coord: Arc<ShutdownCoordinator>,
        commands: Arc<Mutex<Vec<AppCommand>>>,
        dir: tempfile::TempDir,
    }

    impl QuittingApp {
        /// Stores settings that no window hears of, so a window that saved everything it
        /// shows would reset them.
        fn new() -> anyhow::Result<Self> {
            let dir = tempfile::tempdir()?;
            let (coord, store) = coordinator_for_quit_test(&dir.path().join("last_edit.db"))?;
            store.set_setting_json("ui.preferences.v1", &Self::stored_before())?;

            let cx = TestAppContext::single();
            let windows = HotkeyWindowRouter::default();
            cx.update(|cx| {
                gpui_kit::init(cx);
                install_quit_hooks(cx, &coord, &windows);
            });
            Ok(Self {
                cx,
                windows,
                coord,
                commands: Arc::default(),
                dir,
            })
        }

        fn stored_before() -> AppPreferences {
            AppPreferences {
                active_theme_name: "Tokyo Night".into(),
                monthly_budget_usd: 500.0,
                ..AppPreferences::default()
            }
        }

        fn open_window(&mut self) -> (AnyWindowHandle, WeakEntity<ShaleRootView>) {
            let commands = Arc::clone(&self.commands);
            let on_command: CommandCallback = Arc::new(move |command| {
                commands
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(command);
            });
            let windows = self.windows.clone();
            let opened = Arc::new(Mutex::new(None));
            let result = Arc::clone(&opened);
            self.cx.update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
                    let view = cx.new(|cx| {
                        // The typed-in fields exist only while they are shown.
                        let mut state = ShaleUiState::default();
                        state.inspector_collapsed = false;
                        state.inspector_user_pinned_open = true;
                        state.inspector_system_prompt_open = true;
                        ShaleRootView::with_state(state, on_command, window, cx)
                    });
                    windows.register(&view, window, cx);
                    *result.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((window.window_handle(), view.downgrade()));
                    view
                })
                .detach();
            });
            self.cx.run_until_parked();
            let window = opened.lock().unwrap_or_else(|e| e.into_inner()).take();
            window.expect("window opened")
        }

        fn type_prompt(
            &mut self,
            (handle, view): &(AnyWindowHandle, WeakEntity<ShaleRootView>),
            text: &str,
        ) {
            let view = view.upgrade().expect("view is alive");
            self.cx
                .update_window(*handle, |_, window, cx| {
                    let input = view.read(cx).inspector_system_prompt_input().clone();
                    input.update(cx, |input, cx| input.replace_all(text, window, cx));
                })
                .expect("window is open");
        }

        fn type_max_tokens(
            &mut self,
            (handle, view): &(AnyWindowHandle, WeakEntity<ShaleRootView>),
            text: &str,
        ) {
            let view = view.upgrade().expect("view is alive");
            self.cx
                .update_window(*handle, |_, window, cx| {
                    let input = view.read(cx).max_tokens_input().clone();
                    input.update(cx, |input, cx| input.replace_all(text, window, cx));
                })
                .expect("window is open");
        }

        fn sent_changes(&self) -> usize {
            let commands = self.commands.lock().unwrap_or_else(|e| e.into_inner());
            commands
                .iter()
                .filter(|command| matches!(command, AppCommand::ChangePreference { .. }))
                .count()
        }

        /// Waits for the shutdown worker and reads the settings as the next start would.
        fn stored_after(&self) -> anyhow::Result<AppPreferences> {
            self.coord.wait_finished();
            let store = Store::open(
                self.dir.path().join("last_edit.db"),
                Arc::new(MemorySecretStore::new()),
            )?;
            Ok(store
                .get_setting_json("ui.preferences.v1")?
                .expect("stored settings"))
        }
    }

    #[test]
    fn closing_the_only_window_saves_text_typed_just_before() -> anyhow::Result<()> {
        let mut app = QuittingApp::new()?;
        let window = app.open_window();
        app.type_prompt(&window, "Answer in French.");
        assert_eq!(app.sent_changes(), 0, "the edit must still be waiting");

        app.cx
            .update_window(window.0, |_, window, _| window.remove_window())?;

        let mut expected = QuittingApp::stored_before();
        expected.model_params.system_prompt = Some("Answer in French.".into());
        assert_eq!(app.stored_after()?, expected);
        app.cx.quit();
        Ok(())
    }

    #[test]
    fn quitting_saves_the_latest_unsaved_edits_of_all_windows() -> anyhow::Result<()> {
        let mut app = QuittingApp::new()?;
        let first = app.open_window();
        let second = app.open_window();
        // Sent after the pause, but the engine stops before it gets to it.
        app.type_max_tokens(&second, "2048");
        app.cx.executor().advance_clock(Duration::from_secs(1));
        app.cx.run_until_parked();
        assert_eq!(app.sent_changes(), 1);
        // The window that was opened first holds the later edit of the same setting.
        app.type_prompt(&second, "Older");
        app.type_prompt(&first, "Newer");
        assert_eq!(app.sent_changes(), 1);

        app.cx.quit();

        let mut expected = QuittingApp::stored_before();
        expected.model_params.system_prompt = Some("Newer".into());
        expected.model_params.max_tokens = Some(2048);
        assert_eq!(app.stored_after()?, expected);
        Ok(())
    }

    #[test]
    fn quitting_does_not_save_the_beginning_of_an_invalid_token_limit() -> anyhow::Result<()> {
        let mut app = QuittingApp::new()?;
        let window = app.open_window();
        let view = window.1.upgrade().expect("view is alive");
        app.cx.update(|cx| {
            view.update(cx, |view, _| {
                view.state_mut().model_params.max_tokens = Some(8192);
            });
        });
        drop(view);
        for text in ["1", "16", "16,"] {
            app.type_max_tokens(&window, text);
        }
        assert_eq!(app.sent_changes(), 0, "the edit must still be waiting");

        app.cx.quit();

        assert_eq!(app.stored_after()?.model_params.max_tokens, Some(8192));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn termination_signal_saves_text_typed_just_before() -> anyhow::Result<()> {
        let mut app = QuittingApp::new()?;
        let (signal_tx, signal_rx) = tokio::sync::oneshot::channel();
        let (coord, windows) = (Arc::clone(&app.coord), app.windows.clone());
        app.cx
            .update(|cx| quit_on_termination_signal(cx, &coord, &windows, signal_rx));
        let window = app.open_window();
        app.type_prompt(&window, "Answer in French.");

        signal_tx.send(()).expect("signal receiver is alive");
        app.cx.run_until_parked();

        let stored = app.stored_after()?;
        assert_eq!(
            stored.model_params.system_prompt.as_deref(),
            Some("Answer in French.")
        );
        app.cx.quit();
        Ok(())
    }

    /// The note that is being written must reach the engine before it is told to stop.
    #[test]
    fn open_rating_note_is_sent_before_the_engine_stops() -> anyhow::Result<()> {
        use gpui::AppContext as _;
        use shale_core::{AppCommand, ConversationId, MessageId, RatedReply, Thumb};

        for close_window in [true, false] {
            let dir = tempfile::tempdir()?;
            let (coord, store) = coordinator_for_quit_test(&dir.path().join("note.db"))?;
            drop(store);
            let ui_stop = coord.ui_stop_token();
            let stopped_when_sent = Arc::new(Mutex::new(Vec::new()));
            let sent = Arc::clone(&stopped_when_sent);
            let on_command: shale_ui::CommandCallback = Arc::new(move |command| {
                if matches!(command, AppCommand::RateReply { .. }) {
                    let mut sent = sent.lock().unwrap_or_else(|e| e.into_inner());
                    sent.push(ui_stop.is_cancelled());
                }
            });

            let mut cx = gpui::TestAppContext::single();
            cx.update(|cx| {
                gpui_kit::init(cx);
                install_quit_hooks(cx, &coord, &HotkeyWindowRouter::default());
            });
            let mut state = shale_ui::ShaleUiState::default();
            state.rating_note_editor = Some(shale_ui::state::RatingNoteEditor {
                reply: RatedReply::Message {
                    conversation_id: ConversationId::new(),
                    message_id: MessageId::new(),
                },
                thumb: Thumb::Down,
            });
            let window = cx.add_window(|window, cx| {
                let view =
                    cx.new(|cx| shale_ui::ShaleRootView::with_state(state, on_command, window, cx));
                let note = view.read(cx).rating_note_input().clone();
                note.update(cx, |note, cx| note.set_value("Too long", window, cx));
                gpui_kit::component::Root::new(view, window, cx)
            });
            if close_window {
                window.update(&mut cx, |_, window, _| window.remove_window())?;
                cx.run_until_parked();
                assert!(coord.ui_stop_token().is_cancelled());
            }
            cx.quit();
            assert_eq!(
                *stopped_when_sent.lock().unwrap_or_else(|e| e.into_inner()),
                [false],
                "close window: {close_window}"
            );
        }
        Ok(())
    }

    fn coordinator_for_quit_test(
        db_path: &Path,
    ) -> anyhow::Result<(Arc<ShutdownCoordinator>, Arc<Store>)> {
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let store = open_store_with_recovery(db_path, Arc::clone(&secrets))?.store;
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
        let (mock_backend, _controller) =
            shale_app::MockHotkeyBackend::new(shale_app::Platform::Linux);
        let (mut hotkey_daemon, _hotkey_rx) = HotkeyDaemon::new(Box::new(mock_backend));
        let outcome = hotkey_daemon.start_with_quick_ask();
        let deferred_hotkey = DeferredHotkeyDaemon::from_started(hotkey_daemon, outcome);
        let coord = ShutdownCoordinator::new(handle, deferred_hotkey, runtime, Arc::clone(&store));
        Ok((coord, store))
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
