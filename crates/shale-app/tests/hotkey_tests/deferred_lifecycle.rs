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

fn portal_missing() -> BackendAvailability {
    BackendAvailability::Unavailable {
        reason: "portal is not running".to_owned(),
        fallback_instructions: "start the portal".to_owned(),
    }
}

/// Sends `command` through the request channel and serves it on this thread.
fn serve_request(daemon: &DeferredHotkeyDaemon, command: HotkeyCommand) -> HotkeyReply {
    let (requests, mut rx) = HotkeyRequestSender::channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("test runtime");
    let (reply, ()) = runtime.block_on(async {
        tokio::join!(requests.request(command), async {
            daemon.handle_request(rx.recv().await.expect("queued request"));
        })
    });
    reply.expect("daemon must reply")
}

pub(super) fn serve_command(
    daemon: &DeferredHotkeyDaemon,
    command: HotkeyCommand,
) -> shale_core::GlobalHotkeyStatus {
    serve_request(daemon, command).status
}

fn rebind_command(shortcut: &str) -> HotkeyCommand {
    HotkeyCommand::RebindQuickAsk {
        shortcut: shortcut.to_owned(),
    }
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
    let status = serve_command(&daemon, rebind_command("Ctrl+Alt+J"));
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
    // The backend is unavailable at startup and nothing registers, so the rebind below is
    // the first (gated) backend registration.
    controller.set_availability(portal_missing());
    let (daemon, _rx) = DeferredHotkeyDaemon::pending();
    daemon.start_inline_with_factory(move || Box::new(backend));
    assert!(daemon.is_ready());
    controller.set_availability(BackendAvailability::Available);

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
    // One stop resets the degraded backend before the new probe, one is the shutdown.
    assert_eq!(controller.stopped_count(), 2);
}

#[test]
fn deferred_hotkey_rejected_rebind_is_not_accepted_or_retried() {
    let previous = parse_shortcut("Ctrl+Alt+K").expect("shortcut");
    let taken = parse_shortcut("Ctrl+Alt+J").expect("shortcut");
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    controller.inject_external_conflict(taken, "other-app");
    let (daemon, _rx) = DeferredHotkeyDaemon::pending();
    daemon.start_inline_with_factory(move || Box::new(backend));

    assert!(serve_request(&daemon, rebind_command("Ctrl+Alt+K")).accepted_rebind);

    // Held by another application, and reserved by Linux.
    for rejected in ["Ctrl+Alt+J", "Ctrl+Alt+F5"] {
        let reply = serve_request(&daemon, rebind_command(rejected));
        assert!(!reply.accepted_rebind, "{rejected}");
        assert_eq!(reply.status.state, shale_core::GlobalHotkeyState::Error);
        assert!(controller.simulate_shortcut_press(previous, None));
    }

    // A refresh keeps the accepted shortcut, even once the rejected one is free.
    controller.clear_external_conflict(taken);
    let reply = serve_request(&daemon, HotkeyCommand::RefreshStatus);
    assert_eq!(reply.status.state, shale_core::GlobalHotkeyState::Active);
    assert_eq!(reply.status.shortcut, "Ctrl+Alt+K");
    assert!(!reply.accepted_rebind);
    assert!(controller.simulate_shortcut_press(previous, None));
}

#[test]
fn deferred_hotkey_unregistrable_saved_shortcut_falls_back_to_default() {
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    let (daemon, mut rx) = DeferredHotkeyDaemon::pending_with_shortcut("Ctrl+Alt+F5");
    daemon.start_inline_with_factory(move || Box::new(backend));

    // The user is told, and the default works.
    assert!(matches!(
        rx.try_recv(),
        Ok(HotkeyEvent::RegistrationFailed { .. })
    ));
    assert!(controller.simulate_shortcut_press(GlobalShortcut::default_quick_ask(), None));
    let status = serve_command(&daemon, HotkeyCommand::RefreshStatus);
    assert_eq!(status.state, shale_core::GlobalHotkeyState::Active);
}

#[test]
fn deferred_hotkey_saved_shortcut_that_shale_uses_itself_falls_back_and_tells_the_user() {
    let new_window = parse_shortcut("CmdOrCtrl+Shift+N").expect("shortcut");
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    let (daemon, mut rx) = DeferredHotkeyDaemon::pending_with_shortcut(QuickAskShortcutConfig {
        shortcut: "Ctrl+Shift+N".to_owned(),
        in_app_shortcuts: vec![InAppShortcut {
            shortcut: new_window,
            label: "New Window".to_owned(),
        }],
    });
    daemon.start_inline_with_factory(move || Box::new(backend));

    let Ok(event @ HotkeyEvent::RegistrationFailed { .. }) = rx.try_recv() else {
        panic!("the user must be told");
    };
    let Some(shale_core::CoreEvent::Notification { message, .. }) =
        shale_app::hotkey_event_to_core_event(event)
    else {
        panic!("the user must see a notification");
    };
    assert!(message.contains("'New Window'"), "{message}");
    assert!(
        message.contains("falls back to Ctrl+Shift+Space"),
        "{message}"
    );

    assert!(!controller.simulate_shortcut_press(new_window, None));
    assert!(controller.simulate_shortcut_press(GlobalShortcut::default_quick_ask(), None));

    // A rebind follows the same rules.
    let reply = serve_request(&daemon, rebind_command("Ctrl+Shift+N"));
    assert!(!reply.accepted_rebind);
    assert_eq!(reply.status.state, shale_core::GlobalHotkeyState::Error);
}

#[test]
fn deferred_hotkey_updates_conflicts_when_in_app_shortcuts_change() {
    let old_shortcut = parse_shortcut("Ctrl+Shift+N").expect("shortcut");
    let new_shortcut = parse_shortcut("Alt+Shift+B").expect("shortcut");
    let (backend, _controller) = MockHotkeyBackend::new(Platform::Linux);
    let (daemon, _rx) = DeferredHotkeyDaemon::pending_with_shortcut(QuickAskShortcutConfig {
        shortcut: "Ctrl+Shift+Space".to_owned(),
        in_app_shortcuts: vec![InAppShortcut {
            shortcut: old_shortcut,
            label: "New Window".to_owned(),
        }],
    });
    daemon.start_inline_with_factory(move || Box::new(backend));

    let blocked_old = serve_request(&daemon, rebind_command("Ctrl+Shift+N"));
    assert!(!blocked_old.accepted_rebind);
    let allowed_new = serve_request(&daemon, rebind_command("Alt+Shift+B"));
    assert!(allowed_new.accepted_rebind);

    // After in-app keybindings move to Alt+Shift+B, Ctrl+Shift+N is freed and Alt+Shift+B conflicts.
    daemon.set_in_app_shortcuts(vec![InAppShortcut {
        shortcut: new_shortcut,
        label: "Toggle Sidebar".to_owned(),
    }]);
    let blocked_new = serve_request(&daemon, rebind_command("Alt+Shift+B"));
    assert!(!blocked_new.accepted_rebind);
    let freed_old = serve_request(&daemon, rebind_command("Ctrl+Shift+N"));
    assert!(freed_old.accepted_rebind);
}

#[test]
fn hotkey_status_carries_the_alt_gr_warning_on_linux() {
    let (backend, _controller) = MockHotkeyBackend::new(Platform::Linux);
    let (daemon, _rx) = DeferredHotkeyDaemon::pending_with_shortcut("Ctrl+Alt+K");
    daemon.start_inline_with_factory(move || Box::new(backend));
    let status = serve_command(&daemon, HotkeyCommand::RefreshStatus);
    assert_eq!(status.state, shale_core::GlobalHotkeyState::Active);
    assert!(status.diagnostic.is_some_and(|text| text.contains("AltGr")));
}

#[test]
fn windows_refuses_a_shortcut_that_blocks_alt_gr() {
    let (backend, controller) = MockHotkeyBackend::new(Platform::Windows);
    let (daemon, mut rx) = DeferredHotkeyDaemon::pending_with_shortcut("Ctrl+Alt+Q");
    daemon.start_inline_with_factory(move || Box::new(backend));
    assert!(matches!(
        rx.try_recv(),
        Ok(HotkeyEvent::RegistrationFailed {
            reason: RegistrationFailureReason::InvalidShortcut { ref detail },
            ..
        }) if detail.contains("AltGr")
    ));
    assert!(!controller.simulate_shortcut_press(parse_shortcut("Ctrl+Alt+Q").unwrap(), None));
    assert!(controller.simulate_shortcut_press(GlobalShortcut::default_quick_ask(), None));
}

#[test]
fn deferred_hotkey_refresh_probes_a_degraded_backend_again() {
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    controller.set_availability(portal_missing());
    let (daemon, _rx) = DeferredHotkeyDaemon::pending_with_shortcut("Ctrl+Alt+K");
    daemon.start_inline_with_factory(move || Box::new(backend));

    let status = serve_command(&daemon, HotkeyCommand::RefreshStatus);
    assert_eq!(status.state, shale_core::GlobalHotkeyState::Degraded);

    // Nothing can be bound yet, so a valid choice is kept for later and a reserved one is not.
    let reply = serve_request(&daemon, rebind_command("Ctrl+Alt+J"));
    assert!(reply.accepted_rebind);
    assert_eq!(reply.status.state, shale_core::GlobalHotkeyState::Degraded);
    assert!(!serve_request(&daemon, rebind_command("Ctrl+Alt+F5")).accepted_rebind);

    // The portal starts after Shale.
    controller.set_availability(BackendAvailability::Available);
    let status = serve_command(&daemon, HotkeyCommand::RefreshStatus);
    assert_eq!(status.state, shale_core::GlobalHotkeyState::Active);
    assert_eq!(status.shortcut, "Ctrl+Alt+J");
    assert!(controller.simulate_shortcut_press(parse_shortcut("Ctrl+Alt+J").unwrap(), None));
    assert!(matches!(
        daemon.try_outcome(),
        Some(DaemonStartOutcome::Active { .. })
    ));
}
