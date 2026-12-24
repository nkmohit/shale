use super::*;

#[test]
fn session_env_detects_wayland_x11_headless_and_compositor_guidance() {
    let wayland_env = SessionEnv {
        wayland_display: Some("wayland-0".to_owned()),
        x11_display: Some(":0".to_owned()),
        xdg_session_type: Some("wayland".to_owned()),
        xdg_current_desktop: Some("Hyprland".to_owned()),
        dbus_session_bus_address: Some("unix:path=/run/user/1000/bus,guid=abc123".to_owned()),
        xdg_runtime_dir: Some("/run/user/1000".to_owned()),
    };
    assert_eq!(
        wayland_env.detect_linux_session(),
        LinuxSessionKind::Wayland
    );
    assert_eq!(
        wayland_env.dbus_unix_socket_path().as_deref(),
        Some("/run/user/1000/bus")
    );
    assert!(
        wayland_env
            .wayland_fallback_instructions()
            .contains("hyprland.conf")
    );
    assert_eq!(
        select_linux_backend(wayland_env).kind(),
        BackendKind::WaylandXdgPortal
    );

    let gnome_env = SessionEnv {
        xdg_current_desktop: Some("ubuntu:GNOME".to_owned()),
        ..SessionEnv::default()
    };
    assert!(
        gnome_env
            .wayland_fallback_instructions()
            .contains("xdg-desktop-portal-gnome")
    );

    let kde_env = SessionEnv {
        xdg_current_desktop: Some("KDE".to_owned()),
        ..SessionEnv::default()
    };
    assert!(
        kde_env
            .wayland_fallback_instructions()
            .contains("xdg-desktop-portal-kde")
    );

    let sway_env = SessionEnv {
        xdg_current_desktop: Some("sway".to_owned()),
        ..SessionEnv::default()
    };
    assert!(
        sway_env
            .wayland_fallback_instructions()
            .contains("sway/config")
    );

    let x11_env = SessionEnv {
        x11_display: Some(":1".to_owned()),
        xdg_session_type: Some("x11".to_owned()),
        ..SessionEnv::default()
    };
    assert_eq!(x11_env.detect_linux_session(), LinuxSessionKind::X11);
    assert_eq!(select_linux_backend(x11_env).kind(), BackendKind::X11);

    let headless_env = SessionEnv::default();
    assert_eq!(
        headless_env.detect_linux_session(),
        LinuxSessionKind::Headless
    );
    assert_eq!(
        select_linux_backend(headless_env).kind(),
        BackendKind::HeadlessFallback
    );

    assert_eq!(
        parse_dbus_unix_path("unix:path=/tmp/dbus-test,guid=123").as_deref(),
        Some("/tmp/dbus-test")
    );
    assert_eq!(parse_dbus_unix_path("tcp:host=127.0.0.1,port=1234"), None);
}

#[test]
fn xdg_portal_session_state_machine_full_lifecycle_and_signals() {
    let mut session = XdgPortalSession::new("io.shale.Desktop");
    assert_eq!(session.state(), &PortalSessionState::Disconnected);

    let create_req = session.begin_create_session().expect("create session req");
    assert!(matches!(
        create_req,
        PortalRequest::CreateSession {
            bus_name: XDG_PORTAL_BUS_NAME,
            object_path: XDG_PORTAL_OBJECT_PATH,
            interface: XDG_GLOBAL_SHORTCUTS_INTERFACE,
            ref handle_token,
            ref session_handle_token,
        } if !handle_token.contains('.') && !session_handle_token.contains('.')
    ));
    assert!(matches!(
        session.state(),
        PortalSessionState::CreatingSession { .. }
    ));

    let handle = session
        .on_create_session_response(
            0,
            Some("/org/freedesktop/portal/desktop/session/1_42/shale_sess_2".to_owned()),
        )
        .expect("session opened");
    assert_eq!(session.session_handle(), Some(handle.as_str()));

    let bind_req = session
        .begin_bind_shortcuts("", &[ShortcutBinding::default_quick_ask()])
        .expect("bind shortcuts req");
    match &bind_req {
        PortalRequest::BindShortcuts { shortcuts, .. } => {
            assert_eq!(shortcuts.len(), 1);
            assert_eq!(shortcuts[0].id, QUICK_ASK_SHORTCUT_ID);
            assert_eq!(shortcuts[0].preferred_trigger, "<Control><Shift>space");
            assert_eq!(
                shortcuts[0].to_json_value()["options"]["preferred_trigger"],
                "<Control><Shift>space"
            );
        }
        other => panic!("expected BindShortcuts, got {other:?}"),
    }

    // Compositor may grant a user-chosen alternative trigger (e.g. Super+Shift+Space).
    let granted_shortcut = parse_shortcut("Super+Shift+Space").expect("reassigned shortcut");
    let bound = session
        .on_bind_shortcuts_response(
            0,
            vec![BoundPortalShortcut {
                id: QUICK_ASK_SHORTCUT_ID.to_owned(),
                description: "Toggle Shale Quick Ask".to_owned(),
                trigger_description: "Super+Shift+Space".to_owned(),
                effective_shortcut: Some(granted_shortcut),
            }],
        )
        .expect("bind succeeded");
    assert_eq!(bound.len(), 1);
    assert!(matches!(session.state(), PortalSessionState::Bound { .. }));

    // Wrong session handle is ignored.
    assert!(
        session
            .on_activated_signal("/wrong/session", QUICK_ASK_SHORTCUT_ID, 100)
            .is_none()
    );

    // Matching session handle emits Triggered with the compositor's effective shortcut.
    let triggered = session
        .on_activated_signal(&handle, QUICK_ASK_SHORTCUT_ID, 555)
        .expect("activated event");
    assert_eq!(
        triggered,
        HotkeyEvent::Triggered {
            id: QUICK_ASK_SHORTCUT_ID.to_owned(),
            action: HotkeyAction::ToggleQuickAsk,
            shortcut: granted_shortcut,
            backend: BackendKind::WaylandXdgPortal,
            timestamp_ms: Some(555),
        }
    );
    assert!(session.is_pressed(QUICK_ASK_SHORTCUT_ID));
    assert!(session.on_deactivated_signal(&handle, QUICK_ASK_SHORTCUT_ID));
    assert!(!session.is_pressed(QUICK_ASK_SHORTCUT_ID));

    // User edits shortcut in GNOME/KDE Settings -> ShortcutsChanged signal updates state.
    let new_shortcut = parse_shortcut("Alt+Space").expect("alt space");
    assert!(session.on_shortcuts_changed_signal(
        &handle,
        vec![BoundPortalShortcut {
            id: QUICK_ASK_SHORTCUT_ID.to_owned(),
            description: "Toggle Shale Quick Ask".to_owned(),
            trigger_description: "Alt+Space".to_owned(),
            effective_shortcut: Some(new_shortcut),
        }],
    ));
    let updated_trigger = session
        .on_activated_signal(&handle, QUICK_ASK_SHORTCUT_ID, 777)
        .expect("updated activated event");
    assert!(matches!(
        updated_trigger,
        HotkeyEvent::Triggered { shortcut, .. } if shortcut == new_shortcut
    ));

    let list_req = session.list_shortcuts_request().expect("list shortcuts");
    assert!(matches!(list_req, PortalRequest::ListShortcuts { .. }));

    let close_req = session.close().expect("close session req");
    assert_eq!(
        close_req,
        PortalRequest::CloseSession {
            bus_name: XDG_PORTAL_BUS_NAME,
            session_handle: handle,
            interface: XDG_SESSION_INTERFACE,
        }
    );
    assert_eq!(session.state(), &PortalSessionState::Closed);
}

#[test]
fn xdg_portal_session_handles_user_cancel_and_error_responses() {
    let mut cancelled = XdgPortalSession::new("shale");
    cancelled.begin_create_session().expect("begin");
    assert!(matches!(
        cancelled.on_create_session_response(1, None),
        Err(HotkeyError::PermissionDenied {
            backend: BackendKind::WaylandXdgPortal,
            ..
        })
    ));
    assert!(matches!(
        cancelled.state(),
        PortalSessionState::Unavailable { .. }
    ));

    let mut failed = XdgPortalSession::new("shale");
    failed.begin_create_session().expect("begin");
    assert!(matches!(
        failed.on_create_session_response(2, None),
        Err(HotkeyError::PortalUnavailable {
            backend: BackendKind::WaylandXdgPortal,
            ..
        })
    ));
}

struct InMemoryPortalTransport {
    session_handle: String,
    closed_handles: Arc<Mutex<Vec<String>>>,
}

impl PortalTransport for InMemoryPortalTransport {
    fn probe(&self, _env: &SessionEnv) -> BackendAvailability {
        BackendAvailability::Available
    }

    fn create_session(
        &mut self,
        _request: &PortalRequest,
    ) -> Result<(u32, Option<String>), String> {
        Ok((0, Some(self.session_handle.clone())))
    }

    fn bind_shortcuts(
        &mut self,
        request: &PortalRequest,
    ) -> Result<(u32, Vec<BoundPortalShortcut>), String> {
        match request {
            PortalRequest::BindShortcuts { shortcuts, .. } => {
                let bound = shortcuts
                    .iter()
                    .map(|spec| BoundPortalShortcut {
                        id: spec.id.clone(),
                        description: spec.description.clone(),
                        trigger_description: spec.preferred_trigger.clone(),
                        effective_shortcut: parse_xdg_trigger(&spec.preferred_trigger).ok(),
                    })
                    .collect();
                Ok((0, bound))
            }
            _ => Err("unexpected request".to_owned()),
        }
    }

    fn close_session(&mut self, request: &PortalRequest) -> Result<(), String> {
        if let PortalRequest::CloseSession { session_handle, .. } = request {
            let mut guard = self.closed_handles.lock().expect("lock closed handles");
            guard.push(session_handle.clone());
        }
        Ok(())
    }
}

#[test]
fn wayland_portal_backend_end_to_end_with_daemon_and_in_memory_transport() {
    let closed_handles = Arc::new(Mutex::new(Vec::new()));
    let transport = InMemoryPortalTransport {
        session_handle: "/org/freedesktop/portal/desktop/session/1_9/shale_1".to_owned(),
        closed_handles: Arc::clone(&closed_handles),
    };
    let env = SessionEnv {
        wayland_display: Some("wayland-0".to_owned()),
        xdg_session_type: Some("wayland".to_owned()),
        ..SessionEnv::default()
    };

    let mut backend = WaylandPortalBackend::with_transport(env, Box::new(transport));
    let (sink, mut rx) = shale_app::hotkey::HotkeyEventSink::channel();
    backend.start(sink).expect("wayland portal start");

    let reg = backend
        .register(&ShortcutBinding::default_quick_ask())
        .expect("wayland portal register");
    assert_eq!(reg.backend, BackendKind::WaylandXdgPortal);
    assert_eq!(
        reg.portal_trigger_description.as_deref(),
        Some("<Control><Shift>space")
    );
    assert_eq!(backend.active_bindings().len(), 1);

    assert!(backend.handle_activated_signal(
        "/org/freedesktop/portal/desktop/session/1_9/shale_1",
        QUICK_ASK_SHORTCUT_ID,
        99_000,
    ));
    let ev = rx.try_recv().expect("portal activated event");
    assert!(matches!(
        ev,
        HotkeyEvent::Triggered {
            backend: BackendKind::WaylandXdgPortal,
            action: HotkeyAction::ToggleQuickAsk,
            timestamp_ms: Some(99_000),
            ..
        }
    ));

    backend.stop().expect("wayland portal stop");
    assert!(backend.active_bindings().is_empty());
    assert_eq!(
        *closed_handles.lock().expect("lock"),
        vec!["/org/freedesktop/portal/desktop/session/1_9/shale_1".to_owned()]
    );
}

#[test]
fn wayland_portal_daemon_degrades_gracefully_when_transport_is_unavailable() {
    let wayland_env = SessionEnv {
        wayland_display: Some("wayland-0".to_owned()),
        xdg_session_type: Some("wayland".to_owned()),
        xdg_current_desktop: Some("GNOME".to_owned()),
        ..SessionEnv::default()
    };
    let backend = WaylandPortalBackend::new(wayland_env);
    let (mut daemon, mut rx) = HotkeyDaemon::new(Box::new(backend));

    let outcome = daemon.start();
    assert!(matches!(
        outcome,
        DaemonStartOutcome::Degraded {
            backend: BackendKind::WaylandXdgPortal,
            ..
        }
    ));
    assert!(daemon.is_degraded());
    let ev = rx.try_recv().expect("portal unavailable event");
    assert!(matches!(
        ev,
        HotkeyEvent::PortalUnavailable {
            backend: BackendKind::WaylandXdgPortal,
            ref fallback_instructions,
            ..
        } if fallback_instructions.contains("GNOME")
    ));
}

#[test]
fn xdg_portal_session_rejects_out_of_order_transitions_and_bind_decline() {
    let mut session = XdgPortalSession::new("shale");

    // Cannot bind before CreateSession completes.
    assert!(matches!(
        session.begin_bind_shortcuts("", &[ShortcutBinding::default_quick_ask()]),
        Err(HotkeyError::PortalUnavailable { .. })
    ));
    assert!(matches!(
        session.list_shortcuts_request(),
        Err(HotkeyError::PortalUnavailable { .. })
    ));

    // Unexpected CreateSession response before request fails.
    assert!(matches!(
        session.on_create_session_response(0, Some("/handle".to_owned())),
        Err(HotkeyError::BackendFailure { .. })
    ));

    session.begin_create_session().expect("begin create");
    // Cannot call begin_create_session while already creating.
    assert!(matches!(
        session.begin_create_session(),
        Err(HotkeyError::BackendFailure { .. })
    ));

    let handle = session
        .on_create_session_response(
            0,
            Some("/org/freedesktop/portal/desktop/session/1/s".to_owned()),
        )
        .expect("open session");

    // User declines BindShortcuts dialog -> PermissionDenied and returns to SessionOpen.
    session
        .begin_bind_shortcuts("", &[ShortcutBinding::default_quick_ask()])
        .expect("begin bind");
    assert!(matches!(
        session.on_bind_shortcuts_response(1, Vec::new()),
        Err(HotkeyError::PermissionDenied {
            backend: BackendKind::WaylandXdgPortal,
            ..
        })
    ));
    assert_eq!(
        session.state(),
        &PortalSessionState::SessionOpen {
            session_handle: handle,
        }
    );
}

#[test]
fn wayland_portal_backend_resyncs_on_unregister_and_respects_reassigned_trigger() {
    struct ReassigningTransport {
        bind_calls: Arc<Mutex<usize>>,
    }

    impl PortalTransport for ReassigningTransport {
        fn probe(&self, _env: &SessionEnv) -> BackendAvailability {
            BackendAvailability::Available
        }

        fn create_session(
            &mut self,
            _request: &PortalRequest,
        ) -> Result<(u32, Option<String>), String> {
            Ok((
                0,
                Some("/org/freedesktop/portal/desktop/session/1/r".to_owned()),
            ))
        }

        fn bind_shortcuts(
            &mut self,
            request: &PortalRequest,
        ) -> Result<(u32, Vec<BoundPortalShortcut>), String> {
            *self.bind_calls.lock().expect("lock") += 1;
            match request {
                PortalRequest::BindShortcuts { shortcuts, .. } => {
                    let granted = shortcuts
                        .iter()
                        .map(|spec| {
                            let (desc, eff) = if spec.id == QUICK_ASK_SHORTCUT_ID {
                                (
                                    "<Super><Shift>space".to_owned(),
                                    parse_xdg_trigger("<Super><Shift>space").ok(),
                                )
                            } else {
                                (
                                    spec.preferred_trigger.clone(),
                                    parse_xdg_trigger(&spec.preferred_trigger).ok(),
                                )
                            };
                            BoundPortalShortcut {
                                id: spec.id.clone(),
                                description: spec.description.clone(),
                                trigger_description: desc,
                                effective_shortcut: eff,
                            }
                        })
                        .collect();
                    Ok((0, granted))
                }
                _ => Err("unexpected request".to_owned()),
            }
        }

        fn close_session(&mut self, _request: &PortalRequest) -> Result<(), String> {
            Ok(())
        }
    }

    let bind_calls = Arc::new(Mutex::new(0usize));
    let transport = ReassigningTransport {
        bind_calls: Arc::clone(&bind_calls),
    };
    let backend = WaylandPortalBackend::with_transport(SessionEnv::default(), Box::new(transport));
    let (mut daemon, _rx) = HotkeyDaemon::new(Box::new(backend));
    daemon.start();

    let reg1 = daemon
        .register(ShortcutBinding::default_quick_ask())
        .expect("register quick ask");
    assert_eq!(
        reg1.effective,
        GlobalShortcut::new(Modifiers::SUPER | Modifiers::SHIFT, KeyCode::Space)
    );

    daemon
        .register(ShortcutBinding::new(
            "new_chat",
            HotkeyAction::NewConversation,
            parse_shortcut("Alt+N").expect("alt n"),
            "New Chat",
        ))
        .expect("register new chat");
    assert_eq!(*bind_calls.lock().expect("lock"), 2);

    // Unregistering one of two shortcuts re-syncs the remaining binding with the portal.
    daemon.unregister("new_chat").expect("unregister new_chat");
    assert_eq!(*bind_calls.lock().expect("lock"), 3);
    assert_eq!(daemon.registered_shortcuts().len(), 1);
}

#[test]
fn wayland_rebind_opens_a_new_session_because_each_session_binds_once() {
    /// Rejects a second `BindShortcuts` on the same session, as the portal
    /// specification allows.
    struct SingleBindTransport {
        sessions_opened: usize,
        bound_current: bool,
        closed: Arc<Mutex<Vec<String>>>,
    }

    impl PortalTransport for SingleBindTransport {
        fn probe(&self, _env: &SessionEnv) -> BackendAvailability {
            BackendAvailability::Available
        }

        fn create_session(
            &mut self,
            _request: &PortalRequest,
        ) -> Result<(u32, Option<String>), String> {
            self.sessions_opened += 1;
            self.bound_current = false;
            Ok((0, Some(format!("/session/{}", self.sessions_opened))))
        }

        fn bind_shortcuts(
            &mut self,
            request: &PortalRequest,
        ) -> Result<(u32, Vec<BoundPortalShortcut>), String> {
            let PortalRequest::BindShortcuts { shortcuts, .. } = request else {
                return Err("unexpected request".to_owned());
            };
            if std::mem::replace(&mut self.bound_current, true) {
                return Err("shortcuts already bound for this session".to_owned());
            }
            let granted = shortcuts
                .iter()
                .map(|spec| BoundPortalShortcut {
                    id: spec.id.clone(),
                    description: spec.description.clone(),
                    trigger_description: spec.preferred_trigger.clone(),
                    effective_shortcut: parse_xdg_trigger(&spec.preferred_trigger).ok(),
                })
                .collect();
            Ok((0, granted))
        }

        fn close_session(&mut self, request: &PortalRequest) -> Result<(), String> {
            if let PortalRequest::CloseSession { session_handle, .. } = request {
                self.closed
                    .lock()
                    .expect("lock")
                    .push(session_handle.clone());
            }
            Ok(())
        }
    }

    let closed = Arc::new(Mutex::new(Vec::new()));
    let transport = SingleBindTransport {
        sessions_opened: 0,
        bound_current: false,
        closed: Arc::clone(&closed),
    };
    let backend = WaylandPortalBackend::with_transport(SessionEnv::default(), Box::new(transport));
    let (mut daemon, _rx) = HotkeyDaemon::new(Box::new(backend));
    daemon.start_with_quick_ask();
    assert_eq!(daemon.registered_shortcuts().len(), 1);

    let rebound = parse_shortcut("Ctrl+Alt+K").expect("shortcut");
    let registered = daemon
        .rebind(QUICK_ASK_SHORTCUT_ID, rebound)
        .expect("rebind on a fresh portal session");
    assert_eq!(registered.effective, rebound);
    assert_eq!(*closed.lock().expect("lock"), vec!["/session/1".to_owned()]);

    daemon.shutdown().expect("shutdown");
    assert_eq!(
        *closed.lock().expect("lock"),
        vec!["/session/1".to_owned(), "/session/2".to_owned()]
    );
}

#[test]
fn wayland_refresh_recovers_after_session_creation_failed_at_startup() {
    /// Fails the first `CreateSession`, like a portal that is still starting.
    struct LateTransport {
        create_calls: usize,
    }

    impl PortalTransport for LateTransport {
        fn probe(&self, _env: &SessionEnv) -> BackendAvailability {
            BackendAvailability::Available
        }

        fn create_session(
            &mut self,
            _request: &PortalRequest,
        ) -> Result<(u32, Option<String>), String> {
            self.create_calls += 1;
            if self.create_calls == 1 {
                return Err("portal is still starting".to_owned());
            }
            Ok((0, Some("/session/late".to_owned())))
        }

        fn bind_shortcuts(
            &mut self,
            request: &PortalRequest,
        ) -> Result<(u32, Vec<BoundPortalShortcut>), String> {
            let PortalRequest::BindShortcuts { shortcuts, .. } = request else {
                return Err("unexpected request".to_owned());
            };
            let granted = shortcuts
                .iter()
                .map(|spec| BoundPortalShortcut {
                    id: spec.id.clone(),
                    description: spec.description.clone(),
                    trigger_description: spec.preferred_trigger.clone(),
                    effective_shortcut: parse_xdg_trigger(&spec.preferred_trigger).ok(),
                })
                .collect();
            Ok((0, granted))
        }

        fn close_session(&mut self, _request: &PortalRequest) -> Result<(), String> {
            Ok(())
        }
    }

    let backend = WaylandPortalBackend::with_transport(
        SessionEnv::default(),
        Box::new(LateTransport { create_calls: 0 }),
    );
    let (mut daemon, _rx) = HotkeyDaemon::new(Box::new(backend));
    daemon.start_with_quick_ask();
    assert!(daemon.is_degraded());

    let status = daemon.refresh_quick_ask_status("Ctrl+Alt+K");
    assert_eq!(status.state, shale_core::GlobalHotkeyState::Active);
    assert_eq!(status.shortcut, "Ctrl+Alt+K");
}

/// A portal whose sessions the test can end.
#[derive(Clone, Default)]
struct RestartingPortal {
    state: Arc<Mutex<RestartingPortalState>>,
}

#[derive(Default)]
struct RestartingPortalState {
    sessions: usize,
    binds: usize,
    /// Number of `CreateSession` calls that fail from now on.
    unreachable: usize,
    callback: Option<PortalSignalCallback>,
}

impl RestartingPortal {
    fn handle(session: usize) -> String {
        format!("/org/freedesktop/portal/desktop/session/1_9/s{session}")
    }

    fn signal(&self, signal: PortalSignal) {
        let callback = self.state.lock().expect("lock").callback.clone();
        callback.expect("signal callback")(signal);
    }

    fn end_session(&self, session: usize) {
        self.signal(PortalSignal::SessionLost {
            session_handle: Self::handle(session),
            reason: "The desktop portal stopped or restarted".to_owned(),
        });
    }

    fn binds(&self) -> usize {
        self.state.lock().expect("lock").binds
    }
}

impl PortalTransport for RestartingPortal {
    fn probe(&self, _env: &SessionEnv) -> BackendAvailability {
        BackendAvailability::Available
    }

    fn attach_signal_callback(&mut self, callback: PortalSignalCallback) {
        self.state.lock().expect("lock").callback = Some(callback);
    }

    fn create_session(
        &mut self,
        _request: &PortalRequest,
    ) -> Result<(u32, Option<String>), String> {
        let mut state = self.state.lock().expect("lock");
        if state.unreachable > 0 {
            state.unreachable -= 1;
            return Err("the portal is not running".to_owned());
        }
        state.sessions += 1;
        Ok((0, Some(Self::handle(state.sessions))))
    }

    fn bind_shortcuts(
        &mut self,
        request: &PortalRequest,
    ) -> Result<(u32, Vec<BoundPortalShortcut>), String> {
        let PortalRequest::BindShortcuts { shortcuts, .. } = request else {
            return Err("unexpected request".to_owned());
        };
        self.state.lock().expect("lock").binds += 1;
        let bound = shortcuts.iter().map(|spec| BoundPortalShortcut {
            id: spec.id.clone(),
            description: spec.description.clone(),
            trigger_description: spec.preferred_trigger.clone(),
            effective_shortcut: parse_xdg_trigger(&spec.preferred_trigger).ok(),
        });
        Ok((0, bound.collect()))
    }

    fn close_session(&mut self, _request: &PortalRequest) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn lost_portal_session_is_reported_and_bound_again_only_once() {
    use shale_core::GlobalHotkeyState::{Active, Degraded};

    let portal = RestartingPortal::default();
    let transport = portal.clone();
    let (daemon, mut events) = DeferredHotkeyDaemon::spawn_with_factory(move || {
        Box::new(WaylandPortalBackend::with_transport(
            SessionEnv::default(),
            Box::new(transport),
        ))
    });
    assert!(matches!(
        daemon.wait_ready_timeout(Duration::from_secs(5)),
        Some(DaemonStartOutcome::Active { .. })
    ));
    let mut next_event = || {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(event) = events.try_recv() {
                return event;
            }
            assert!(Instant::now() < deadline, "no hotkey event");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let status = |event: HotkeyEvent| match event {
        HotkeyEvent::StatusChanged(status) => status,
        other => panic!("expected a status, got {other:?}"),
    };

    // The portal restarts and is not back at the first attempt.
    portal.state.lock().expect("lock").unreachable = 1;
    portal.end_session(1);
    let lost = status(next_event());
    assert_eq!(lost.state, Degraded);
    let diagnostic = lost.diagnostic.expect("reason");
    assert!(diagnostic.contains("stopped or restarted"), "{diagnostic}");
    let back = status(next_event());
    assert_eq!(back.state, Active, "{back:?}");
    assert_eq!(portal.binds(), 2);
    portal.signal(PortalSignal::Activated {
        session_handle: RestartingPortal::handle(2),
        shortcut_id: QUICK_ASK_SHORTCUT_ID.to_owned(),
        timestamp_ms: 7,
    });
    assert!(matches!(next_event(), HotkeyEvent::Triggered { .. }));

    // A late report about the first session changes nothing.
    portal.end_session(1);

    // The next time, Shale connects but leaves the question to the user.
    portal.end_session(2);
    assert_eq!(status(next_event()).state, Degraded);
    assert!(matches!(
        next_event(),
        HotkeyEvent::RegistrationFailed { .. }
    ));
    let unbound = status(next_event());
    assert_eq!(unbound.state, Degraded);
    let diagnostic = unbound.diagnostic.expect("reason");
    assert!(diagnostic.contains("only once"), "{diagnostic}");
    assert_eq!(portal.binds(), 2);

    let reply = super::deferred_lifecycle::serve_command(&daemon, HotkeyCommand::RefreshStatus);
    assert_eq!(reply.state, Active, "{reply:?}");
    assert_eq!(portal.binds(), 3);
    assert_eq!(daemon.shutdown_and_wait(Duration::from_secs(5)), Ok(true));
}
