use super::*;

struct GatedRegisterBackend {
    inner: MockHotkeyBackend,
    entered_register: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release_register: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl GatedRegisterBackend {
    fn new(
        platform: Platform,
    ) -> (
        Self,
        shale_app::MockHotkeyController,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (inner, controller) = MockHotkeyBackend::new(platform);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let backend = Self {
            inner,
            entered_register: Mutex::new(Some(entered_tx)),
            release_register: Mutex::new(Some(release_rx)),
        };
        (backend, controller, entered_rx, release_tx)
    }
}

impl HotkeyBackend for GatedRegisterBackend {
    fn kind(&self) -> BackendKind {
        self.inner.kind()
    }

    fn platform(&self) -> Platform {
        self.inner.platform()
    }

    fn availability(&self) -> BackendAvailability {
        self.inner.availability()
    }

    fn start(&mut self, sink: HotkeyEventSink) -> Result<(), HotkeyError> {
        self.inner.start(sink)
    }

    fn register(
        &mut self,
        binding: &ShortcutBinding,
    ) -> Result<shale_app::RegisteredShortcut, HotkeyError> {
        if let Some(tx) = self
            .entered_register
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
        if let Some(rx) = self
            .release_register
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = rx.recv();
        }
        self.inner.register(binding)
    }

    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        self.inner.unregister(id)
    }

    fn active_bindings(&self) -> Vec<shale_app::RegisteredShortcut> {
        self.inner.active_bindings()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        self.inner.stop()
    }
}

#[test]
fn deferred_hotkey_daemon_does_not_block_startup_and_delivers_events_asynchronously() {
    let (backend, controller, entered_rx, release_tx) = GatedRegisterBackend::new(Platform::Linux);

    let spawn_started = Instant::now();
    let (deferred, mut rx) = DeferredHotkeyDaemon::spawn_with_factory(move || Box::new(backend));
    // Must return immediately without waiting on slow backend registration.
    assert!(
        spawn_started.elapsed() < Duration::from_millis(100),
        "deferred hotkey spawn blocked cold start for {:?}",
        spawn_started.elapsed()
    );

    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("background init thread should reach backend.register()");
    assert!(!deferred.is_ready());
    assert_eq!(deferred.try_outcome(), None);

    // Unblock registration and verify outcome + asynchronous event delivery.
    release_tx.send(()).expect("release slow register");
    let outcome = deferred
        .wait_ready_timeout(Duration::from_secs(2))
        .expect("deferred hotkey should become ready");
    assert_eq!(
        outcome,
        DaemonStartOutcome::Active {
            backend: BackendKind::Mock,
        }
    );
    assert!(deferred.is_ready());
    assert_eq!(controller.active_bindings().len(), 1);

    assert!(controller.simulate_trigger(QUICK_ASK_SHORTCUT_ID, Some(99)));
    let hotkey_event = rx.try_recv().expect("asynchronous Quick Ask event");
    assert_eq!(
        shale_app::hotkey_event_to_core_event(hotkey_event),
        Some(shale_core::CoreEvent::QuickAskTriggered)
    );

    assert_eq!(deferred.shutdown_and_wait(Duration::from_secs(2)), Ok(true));
    assert!(deferred.is_stopped());
    assert_eq!(controller.stopped_count(), 1);
    assert!(controller.active_bindings().is_empty());

    // Subsequent shutdown is idempotent.
    assert_eq!(deferred.shutdown_and_wait(Duration::from_secs(2)), Ok(true));
    assert_eq!(controller.stopped_count(), 1);
}

#[test]
fn deferred_hotkey_daemon_shutdown_while_start_in_flight_unregisters_and_drains_cleanly() {
    let (backend, controller, entered_rx, release_tx) = GatedRegisterBackend::new(Platform::Linux);

    let (deferred, _rx) = DeferredHotkeyDaemon::spawn_with_factory(move || Box::new(backend));
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("background init thread should be blocked inside register()");

    // Requesting shutdown while startup is still in flight must NOT block the caller.
    let req_started = Instant::now();
    deferred
        .request_shutdown()
        .expect("request_shutdown should succeed non-blockingly");
    assert!(
        req_started.elapsed() < Duration::from_millis(100),
        "request_shutdown blocked caller for {:?}",
        req_started.elapsed()
    );
    assert!(!deferred.is_stopped());

    // Release the in-flight registration; the background thread must immediately
    // unregister and stop the daemon cleanly.
    release_tx.send(()).expect("release in-flight register");
    assert!(deferred.wait_shutdown(Duration::from_secs(2)));
    assert!(deferred.is_stopped());
    assert_eq!(controller.stopped_count(), 1);
    assert!(controller.active_bindings().is_empty());
}

#[test]
fn deferred_hotkey_daemon_wait_shutdown_respects_timeout_when_backend_stalls() {
    let (backend, controller, entered_rx, release_tx) = GatedRegisterBackend::new(Platform::Linux);

    let (deferred, _rx) = DeferredHotkeyDaemon::spawn_with_factory(move || Box::new(backend));
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("background init thread should stall in register()");

    deferred
        .request_shutdown()
        .expect("non-blocking shutdown request");

    let wait_started = Instant::now();
    let drained = deferred.wait_shutdown(Duration::from_millis(60));
    assert!(!drained, "stalled backend should hit bounded timeout");
    assert!(
        wait_started.elapsed() < Duration::from_secs(1),
        "wait_shutdown exceeded bounded timeout ({:?})",
        wait_started.elapsed()
    );

    // Release stall and verify final teardown and thread join still succeed cleanly.
    let _ = release_tx.send(());
    assert!(deferred.wait_shutdown(Duration::from_secs(2)));
    assert_eq!(controller.stopped_count(), 1);
    assert!(controller.active_bindings().is_empty());
}

#[test]
fn deferred_hotkey_daemon_pending_inline_startup_runs_on_caller_thread_and_cancels_cleanly() {
    use std::sync::atomic::{AtomicBool, Ordering};

    // Case A: Shutdown requested before deferred inline startup ever runs.
    let (pending, mut rx) = DeferredHotkeyDaemon::pending();
    pending.request_shutdown().expect("cancel pending startup");
    assert!(pending.is_stopped());
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
    ));

    let factory_called = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&factory_called);
    let outcome = pending.start_inline_with_factory(move || {
        flag.store(true, Ordering::SeqCst);
        let (mock, _) = MockHotkeyBackend::new(Platform::MacOs);
        Box::new(mock)
    });
    assert_eq!(outcome, None);
    assert!(
        !factory_called.load(Ordering::SeqCst),
        "factory must not run after pending daemon was shut down"
    );

    // Case B: Inline startup and teardown both execute on the caller thread
    // (preserving macOS Carbon HIToolbox main-thread requirements).
    struct ThreadAuditBackend {
        start_tid: Arc<Mutex<Option<std::thread::ThreadId>>>,
        stop_tid: Arc<Mutex<Option<std::thread::ThreadId>>>,
    }

    impl HotkeyBackend for ThreadAuditBackend {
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
            *self.start_tid.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(std::thread::current().id());
            Ok(())
        }
        fn register(
            &mut self,
            binding: &ShortcutBinding,
        ) -> Result<shale_app::RegisteredShortcut, HotkeyError> {
            Ok(shale_app::RegisteredShortcut {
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
        fn active_bindings(&self) -> Vec<shale_app::RegisteredShortcut> {
            Vec::new()
        }
        fn stop(&mut self) -> Result<(), HotkeyError> {
            *self.stop_tid.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(std::thread::current().id());
            Ok(())
        }
    }

    let start_tid = Arc::new(Mutex::new(None));
    let stop_tid = Arc::new(Mutex::new(None));
    let caller_tid = std::thread::current().id();

    let (pending_live, _rx_live) = DeferredHotkeyDaemon::pending();
    let inline_outcome = pending_live.start_inline_with_factory({
        let start_tid = Arc::clone(&start_tid);
        let stop_tid = Arc::clone(&stop_tid);
        move || {
            Box::new(ThreadAuditBackend {
                start_tid,
                stop_tid,
            })
        }
    });
    assert_eq!(
        inline_outcome,
        Some(DaemonStartOutcome::Active {
            backend: BackendKind::Mock,
        })
    );
    assert_eq!(*start_tid.lock().unwrap(), Some(caller_tid));

    pending_live
        .request_shutdown()
        .expect("synchronous caller-thread shutdown");
    assert_eq!(*stop_tid.lock().unwrap(), Some(caller_tid));
    assert!(pending_live.is_stopped());
}

/// Sends `command` through the request channel and serves it on this thread.
fn serve_command(
    daemon: &DeferredHotkeyDaemon,
    command: HotkeyCommand,
) -> shale_core::GlobalHotkeyStatus {
    let (requests, mut rx) = HotkeyRequestSender::channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("test runtime");
    let (status, ()) = runtime.block_on(async {
        tokio::join!(requests.request(command), async {
            daemon.handle_request(rx.recv().await.expect("queued request"));
        })
    });
    status.expect("daemon must reply")
}

#[test]
fn deferred_hotkey_refresh_retries_configured_shortcut_after_conflict_clears() {
    let shortcut = parse_shortcut("Ctrl+Alt+K").expect("shortcut");
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    controller.inject_external_conflict(shortcut, "other-app");

    let (daemon, _rx) = DeferredHotkeyDaemon::pending_with_shortcut("Ctrl+Alt+K");
    // Before startup a request is answered immediately instead of deadlocking.
    let status = serve_command(&daemon, HotkeyCommand::RefreshStatus);
    assert_eq!(status.state, shale_core::GlobalHotkeyState::Inactive);

    daemon.start_inline_with_factory(move || Box::new(backend));
    assert!(controller.active_bindings().is_empty());
    let status = serve_command(&daemon, HotkeyCommand::RefreshStatus);
    assert_eq!(status.state, shale_core::GlobalHotkeyState::Error);

    controller.clear_external_conflict(shortcut);
    let status = serve_command(&daemon, HotkeyCommand::RefreshStatus);
    assert_eq!(status.state, shale_core::GlobalHotkeyState::Active);
    assert_eq!(status.shortcut, "Ctrl+Alt+K");

    // A rebind that fails keeps the previous working shortcut registered.
    let taken = parse_shortcut("Ctrl+Alt+J").expect("shortcut");
    controller.inject_external_conflict(taken, "other-app");
    let status = serve_command(
        &daemon,
        HotkeyCommand::RebindQuickAsk {
            shortcut: "Ctrl+Alt+J".to_owned(),
        },
    );
    assert_eq!(status.state, shale_core::GlobalHotkeyState::Error);
    assert!(controller.simulate_shortcut_press(shortcut, None));

    assert_eq!(daemon.shutdown_and_wait(Duration::from_secs(2)), Ok(true));
    let status = serve_command(&daemon, HotkeyCommand::RefreshStatus);
    assert_eq!(status.state, shale_core::GlobalHotkeyState::Inactive);
}

#[test]
fn deferred_hotkey_invalid_saved_shortcut_falls_back_to_default() {
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    let (daemon, _rx) = DeferredHotkeyDaemon::pending_with_shortcut("not a shortcut");
    daemon.start_inline_with_factory(move || Box::new(backend));
    assert!(controller.simulate_shortcut_press(GlobalShortcut::default_quick_ask(), None));
}

#[test]
fn deferred_hotkey_shutdown_during_slow_rebind_does_not_block_and_unregisters() {
    let (backend, controller, entered_rx, release_tx) = GatedRegisterBackend::new(Platform::Linux);
    // "Shift+K" is rejected as unsafe before reaching the backend, so the rebind below is
    // the first (gated) backend registration.
    let (daemon, _rx) = DeferredHotkeyDaemon::pending_with_shortcut("Shift+K");
    daemon.start_inline_with_factory(move || Box::new(backend));
    assert!(daemon.is_ready());

    let worker_daemon = Arc::clone(&daemon);
    let worker = std::thread::spawn(move || {
        serve_command(
            &worker_daemon,
            HotkeyCommand::RebindQuickAsk {
                shortcut: "Ctrl+Alt+K".to_owned(),
            },
        )
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("rebind should reach backend.register()");

    // Returns although the backend is still stalled inside the rebind.
    assert_eq!(daemon.request_shutdown(), Ok(()));
    assert!(!daemon.is_stopped());

    release_tx.send(()).expect("release slow register");
    worker.join().expect("rebind worker");
    assert!(daemon.wait_shutdown(Duration::from_secs(5)));
    assert!(controller.active_bindings().is_empty());
    assert_eq!(controller.stopped_count(), 1);
}
