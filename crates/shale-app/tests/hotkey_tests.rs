use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use shale_app::hotkey::{
    BackendAvailability, BackendKind, BoundPortalShortcut, DaemonStartOutcome, DaemonState,
    DeferredHotkeyDaemon, GlobalShortcut, HeadlessBackend, HotkeyAction, HotkeyBackend,
    HotkeyDaemon, HotkeyError, HotkeyEvent, HotkeyEventSink, KeyCode, LinuxSessionKind,
    MacOsBackend, MacOsKeySpec, MacOsPermissionState, MockHotkeyBackend, Modifiers, Platform,
    PortalRequest, PortalSessionState, PortalTransport, QUICK_ASK_SHORTCUT_ID,
    RegistrationFailureReason, SessionEnv, ShortcutBinding, ShortcutParseError,
    WaylandPortalBackend, WindowsBackend, WindowsKeySpec, X11Backend, X11KeySpec,
    XDG_GLOBAL_SHORTCUTS_INTERFACE, XDG_PORTAL_BUS_NAME, XDG_PORTAL_OBJECT_PATH,
    XDG_SESSION_INTERFACE, XdgPortalSession, parse_dbus_unix_path, parse_shortcut,
    parse_xdg_trigger, select_linux_backend,
};

#[cfg(target_os = "windows")]
static WINDOWS_HOTKEY_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn parses_standard_aliases_and_round_trips_canonically() {
    let default_qa = parse_shortcut("CmdOrCtrl+Shift+Space").expect("valid default shortcut");
    assert_eq!(default_qa, GlobalShortcut::default_quick_ask());
    assert_eq!(default_qa.canonical_string(), "CmdOrCtrl+Shift+Space");
    assert_eq!(default_qa.to_string(), "CmdOrCtrl+Shift+Space");
    assert_eq!(
        parse_shortcut(&default_qa.to_string()).expect("round trip"),
        default_qa
    );

    let alias = parse_shortcut("  commandorcontrol + SHIFT + spacebar ").expect("alias parse");
    assert_eq!(alias, default_qa);

    let gpui_mac = parse_shortcut("cmd-shift-space").expect("gpui mac format");
    assert_eq!(
        gpui_mac,
        GlobalShortcut::new(Modifiers::SUPER | Modifiers::SHIFT, KeyCode::Space)
    );

    let gpui_linux = parse_shortcut("ctrl-shift-space").expect("gpui linux format");
    assert_eq!(
        gpui_linux,
        GlobalShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, KeyCode::Space)
    );

    let minus_key = parse_shortcut("Ctrl+-").expect("ctrl minus");
    assert_eq!(
        minus_key,
        GlobalShortcut::new(Modifiers::CTRL, KeyCode::Minus)
    );
    assert_eq!(minus_key.canonical_string(), "Ctrl+-");
    assert_eq!(
        parse_shortcut("Ctrl+-").expect("round trip minus"),
        minus_key
    );
}

#[test]
fn parses_and_round_trips_broad_key_and_json_matrix() {
    let cases = [
        "Ctrl+A",
        "Alt+9",
        "Super+F12",
        "CmdOrCtrl+Enter",
        "Ctrl+Alt+Tab",
        "Ctrl+Shift+Escape",
        "Alt+Backspace",
        "Super+PageUp",
        "Ctrl+Down",
        "CmdOrCtrl+,",
        "Ctrl+Shift+/",
        "Alt+`",
    ];

    for raw in cases {
        let parsed = parse_shortcut(raw).expect("valid shortcut");
        let canonical = parsed.canonical_string();
        assert_eq!(
            parse_shortcut(&canonical).expect("canonical round trip"),
            parsed,
            "failed round trip for {raw}"
        );

        let json_val = parsed.to_json_value();
        assert_eq!(
            GlobalShortcut::from_json_value(&json_val).expect("json object round trip"),
            parsed
        );
        assert_eq!(
            GlobalShortcut::from_json_value(&serde_json::Value::String(canonical))
                .expect("json string round trip"),
            parsed
        );
    }
}

#[test]
fn rejects_invalid_accelerator_and_xdg_inputs() {
    assert_eq!(parse_shortcut(""), Err(ShortcutParseError::Empty));
    assert_eq!(parse_shortcut("   "), Err(ShortcutParseError::Empty));
    assert_eq!(
        parse_shortcut("Ctrl++Space"),
        Err(ShortcutParseError::EmptyToken)
    );
    assert_eq!(parse_shortcut("Ctrl+"), Err(ShortcutParseError::EmptyToken));
    assert_eq!(
        parse_shortcut("Ctrl+Control+Space"),
        Err(ShortcutParseError::DuplicateModifier("Control".to_owned()))
    );
    assert_eq!(
        parse_shortcut("Ctrl+A+B"),
        Err(ShortcutParseError::MultipleKeys("B".to_owned()))
    );
    assert_eq!(
        parse_shortcut("Ctrl+Shift"),
        Err(ShortcutParseError::MissingKey)
    );
    assert_eq!(
        parse_shortcut("Space"),
        Err(ShortcutParseError::MissingModifier)
    );
    assert_eq!(
        parse_shortcut("Ctrl+HyperSpace"),
        Err(ShortcutParseError::UnknownToken("HyperSpace".to_owned()))
    );
    assert!(matches!(
        parse_xdg_trigger("<ControlSpace"),
        Err(ShortcutParseError::MalformedXdgTrigger(_))
    ));
    assert!(matches!(
        parse_xdg_trigger("<>space"),
        Err(ShortcutParseError::MalformedXdgTrigger(_))
    ));
    assert_eq!(
        parse_xdg_trigger("<Control>"),
        Err(ShortcutParseError::MissingKey)
    );
    assert!(matches!(
        parse_xdg_trigger("<Control>space>"),
        Err(ShortcutParseError::MalformedXdgTrigger(_))
    ));
}

#[test]
fn formats_platform_display_labels_and_gpui_keystrokes() {
    let quick_ask = parse_shortcut("CmdOrCtrl+Shift+Space").expect("quick ask");

    assert_eq!(quick_ask.format_for_platform(Platform::MacOs), "⌘⇧Space");
    assert_eq!(
        quick_ask.format_for_platform(Platform::Linux),
        "Ctrl+Shift+Space"
    );
    assert_eq!(
        quick_ask.format_for_platform(Platform::Windows),
        "Ctrl+Shift+Space"
    );

    assert_eq!(
        quick_ask.format_gpui_keystroke(Platform::MacOs),
        "cmd-shift-space"
    );
    assert_eq!(
        quick_ask.format_gpui_keystroke(Platform::Linux),
        "ctrl-shift-space"
    );
    assert_eq!(
        quick_ask.format_gpui_keystroke(Platform::Windows),
        "ctrl-shift-space"
    );

    let super_alt_enter = parse_shortcut("Super+Alt+Enter").expect("super alt enter");
    assert_eq!(super_alt_enter.format_for_platform(Platform::MacOs), "⌘⌥↵");
    assert_eq!(
        super_alt_enter.format_for_platform(Platform::Windows),
        "Alt+Win+Enter"
    );
    assert_eq!(
        super_alt_enter.format_for_platform(Platform::Linux),
        "Alt+Super+Enter"
    );
}

#[test]
fn platform_normalization_resolves_and_deduplicates_cmd_or_ctrl() {
    let portable = parse_shortcut("CmdOrCtrl+Shift+K").expect("portable");

    let mac = portable.normalize_for_platform(Platform::MacOs);
    assert_eq!(mac.modifiers, Modifiers::SUPER | Modifiers::SHIFT);
    assert_eq!(mac.normalize_for_platform(Platform::MacOs), mac);

    let linux = portable.normalize_for_platform(Platform::Linux);
    assert_eq!(linux.modifiers, Modifiers::CTRL | Modifiers::SHIFT);

    let combined = GlobalShortcut::new(Modifiers::CMD_OR_CTRL | Modifiers::CTRL, KeyCode::K);
    assert_eq!(
        combined.normalize_for_platform(Platform::Linux).modifiers,
        Modifiers::CTRL
    );
    assert_eq!(
        combined.normalize_for_platform(Platform::MacOs).modifiers,
        Modifiers::SUPER | Modifiers::CTRL
    );
}

#[test]
fn encodes_and_parses_xdg_portal_trigger_strings() {
    let quick_ask = parse_shortcut("CmdOrCtrl+Shift+Space").expect("quick ask");
    let trigger = quick_ask.format_xdg_trigger();
    assert_eq!(trigger, "<Control><Shift>space");
    assert_eq!(
        parse_xdg_trigger(&trigger).expect("parse xdg trigger"),
        quick_ask.normalize_for_platform(Platform::Linux)
    );
    assert_eq!(
        parse_shortcut("<Control><Shift>space").expect("parse_shortcut delegates xdg"),
        quick_ask.normalize_for_platform(Platform::Linux)
    );

    let combos = [
        ("Ctrl+Alt+Enter", "<Control><Alt>Return"),
        ("Super+F12", "<Super>F12"),
        ("Alt+Shift+PageUp", "<Alt><Shift>Page_Up"),
        ("Ctrl+Backspace", "<Control>BackSpace"),
        ("Ctrl+-", "<Control>minus"),
        ("Ctrl+`", "<Control>grave"),
        ("Ctrl+Shift+A", "<Control><Shift>a"),
    ];
    for (input, expected_xdg) in combos {
        let sc = parse_shortcut(input).expect("valid combo");
        assert_eq!(sc.format_xdg_trigger(), expected_xdg);
        assert_eq!(
            parse_xdg_trigger(expected_xdg).expect("round-trip xdg"),
            sc.normalize_for_platform(Platform::Linux)
        );
    }
}

#[test]
fn validates_unsafe_and_os_reserved_global_shortcuts() {
    let bare_space = GlobalShortcut::new(Modifiers::NONE, KeyCode::Space);
    assert!(matches!(
        bare_space.validate_for_global_registration(Platform::Linux),
        Err(HotkeyError::UnsafeGlobalShortcut { .. })
    ));

    let shift_a = parse_shortcut("Shift+A").expect("shift a");
    assert!(matches!(
        shift_a.validate_for_global_registration(Platform::Linux),
        Err(HotkeyError::UnsafeGlobalShortcut { .. })
    ));

    // Unmodified function keys are permitted if constructed programmatically.
    let f12 = GlobalShortcut::new(Modifiers::NONE, KeyCode::F12);
    assert!(
        f12.validate_for_global_registration(Platform::Linux)
            .is_ok()
    );

    let cad = parse_shortcut("Ctrl+Alt+Delete").expect("cad");
    assert!(matches!(
        cad.validate_for_global_registration(Platform::Linux),
        Err(HotkeyError::ReservedShortcut { .. })
    ));

    let cmd_q = parse_shortcut("Cmd+Q").expect("cmd q");
    assert!(matches!(
        cmd_q.validate_for_global_registration(Platform::MacOs),
        Err(HotkeyError::ReservedShortcut { .. })
    ));
    assert!(
        cmd_q
            .validate_for_global_registration(Platform::Linux)
            .is_ok()
    );

    let alt_f4 = parse_shortcut("Alt+F4").expect("alt f4");
    assert!(matches!(
        alt_f4.validate_for_global_registration(Platform::Windows),
        Err(HotkeyError::ReservedShortcut { .. })
    ));

    let vt_switch = parse_shortcut("Ctrl+Alt+F2").expect("vt switch");
    assert!(matches!(
        vt_switch.validate_for_global_registration(Platform::Linux),
        Err(HotkeyError::ReservedShortcut { .. })
    ));
}

#[test]
fn daemon_detects_internal_conflicts_across_normalized_syntaxes() {
    let (backend, _controller) = MockHotkeyBackend::new(Platform::Linux);
    let (mut daemon, mut rx) = HotkeyDaemon::new(Box::new(backend));

    assert_eq!(
        daemon.start(),
        DaemonStartOutcome::Active {
            backend: BackendKind::Mock
        }
    );

    let first = daemon
        .register(ShortcutBinding::default_quick_ask())
        .expect("register quick ask");
    assert_eq!(
        first.effective,
        GlobalShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, KeyCode::Space)
    );

    // Registering Ctrl+Shift+Space under a different ID must collide with normalized CmdOrCtrl+Shift+Space.
    let second = ShortcutBinding::new(
        "focus_window",
        HotkeyAction::FocusMainWindow,
        parse_shortcut("Ctrl+Shift+Space").expect("ctrl shift space"),
        "Focus Shale",
    );
    let err = daemon
        .register(second)
        .expect_err("expected normalized conflict");
    assert!(matches!(
        err,
        HotkeyError::Conflict {
            conflicting_id: Some(ref existing),
            ..
        } if existing == QUICK_ASK_SHORTCUT_ID
    ));

    let ev = rx.try_recv().expect("conflict failure event emitted");
    assert!(matches!(
        ev,
        HotkeyEvent::RegistrationFailed {
            id,
            reason: RegistrationFailureReason::Conflict {
                existing_id: Some(existing),
                ..
            },
            fallback_instructions,
            ..
        } if id == "focus_window"
            && existing == QUICK_ASK_SHORTCUT_ID
            && !fallback_instructions.is_empty()
    ));

    let report = daemon
        .detect_conflict(
            parse_shortcut("Ctrl+Shift+Space").expect("conflict probe"),
            None,
        )
        .expect("conflict report");
    assert_eq!(
        report.conflicting_id.as_deref(),
        Some(QUICK_ASK_SHORTCUT_ID)
    );
    assert!(!report.is_system_reserved);
    assert!(
        daemon
            .detect_conflict(
                parse_shortcut("Ctrl+Shift+Space").expect("ignore self"),
                Some(QUICK_ASK_SHORTCUT_ID)
            )
            .is_none()
    );
}

#[test]
fn daemon_rejects_duplicate_ids_and_external_os_conflicts() {
    let (backend, controller) = MockHotkeyBackend::new(Platform::MacOs);
    let (mut daemon, mut rx) = HotkeyDaemon::new(Box::new(backend));
    daemon.start();

    daemon
        .register(ShortcutBinding::default_quick_ask())
        .expect("initial registration");

    let dup_id = ShortcutBinding::new(
        QUICK_ASK_SHORTCUT_ID,
        HotkeyAction::ToggleQuickAsk,
        parse_shortcut("Alt+Space").expect("alt space"),
        "Duplicate ID",
    );
    assert!(matches!(
        daemon.register(dup_id),
        Err(HotkeyError::DuplicateId { .. })
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(HotkeyEvent::RegistrationFailed { .. })
    ));

    let alt_space = parse_shortcut("Alt+Space").expect("alt space");
    controller.inject_external_conflict(alt_space, "Spotlight");

    let ext_binding = ShortcutBinding::new(
        "new_chat",
        HotkeyAction::NewConversation,
        alt_space,
        "New Conversation",
    );
    let err = daemon
        .register(ext_binding)
        .expect_err("external OS conflict");
    assert!(matches!(
        err,
        HotkeyError::Conflict {
            conflicting_id: None,
            ..
        }
    ));

    let ev = rx.try_recv().expect("external conflict event");
    assert!(matches!(
        ev,
        HotkeyEvent::RegistrationFailed {
            reason: RegistrationFailureReason::Conflict {
                existing_id: None,
                ref detail,
            },
            ..
        } if detail.contains("Spotlight")
    ));
}

#[test]
fn daemon_rebind_succeeds_and_rolls_back_on_conflict() {
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    let (mut daemon, _rx) = HotkeyDaemon::new(Box::new(backend));
    daemon.start();

    daemon
        .register(ShortcutBinding::default_quick_ask())
        .expect("initial bind");

    let alt_space = parse_shortcut("Alt+Space").expect("alt space");
    let updated = daemon
        .rebind(QUICK_ASK_SHORTCUT_ID, alt_space)
        .expect("rebind succeeds");
    assert_eq!(updated.effective, alt_space);
    assert_eq!(daemon.registered_shortcuts().len(), 1);

    // Inject an external conflict on Ctrl+Alt+K and verify rebind rolls back to Alt+Space.
    let blocked = parse_shortcut("Ctrl+Alt+K").expect("blocked");
    controller.inject_external_conflict(blocked, "WindowManager");

    let err = daemon
        .rebind(QUICK_ASK_SHORTCUT_ID, blocked)
        .expect_err("rebind should fail on external conflict");
    assert!(matches!(err, HotkeyError::Conflict { .. }));

    let restored = daemon
        .get_binding(QUICK_ASK_SHORTCUT_ID)
        .expect("previous shortcut restored on rollback");
    assert_eq!(restored.effective, alt_space);
    assert_eq!(controller.active_bindings().len(), 1);
    assert_eq!(controller.active_bindings()[0].effective, alt_space);
}

#[tokio::test]
async fn daemon_dispatches_triggers_asynchronously_under_50ms_latency() {
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    let (mut daemon, mut rx) = HotkeyDaemon::new(Box::new(backend));
    daemon.start();

    daemon
        .register(ShortcutBinding::default_quick_ask())
        .expect("register quick ask");

    let started = Instant::now();
    assert!(controller.simulate_trigger(QUICK_ASK_SHORTCUT_ID, Some(42_000)));

    let received = tokio::time::timeout(Duration::from_millis(50), rx.recv())
        .await
        .expect("triggered within 50ms budget")
        .expect("channel open");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(50),
        "warm trigger latency exceeded 50ms: {elapsed:?}"
    );

    assert_eq!(
        received,
        HotkeyEvent::Triggered {
            id: QUICK_ASK_SHORTCUT_ID.to_owned(),
            action: HotkeyAction::ToggleQuickAsk,
            shortcut: GlobalShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, KeyCode::Space),
            backend: BackendKind::Mock,
            timestamp_ms: Some(42_000),
        }
    );

    // Also test dispatching by physical shortcut press.
    assert!(controller.simulate_shortcut_press(
        parse_shortcut("Ctrl+Shift+Space").expect("shortcut"),
        Some(42_100)
    ));
    let second = rx.try_recv().expect("second trigger delivered");
    assert!(matches!(
        second,
        HotkeyEvent::Triggered {
            action: HotkeyAction::ToggleQuickAsk,
            timestamp_ms: Some(42_100),
            ..
        }
    ));
}

#[test]
fn daemon_unregisters_cleanly_on_shutdown_and_drop() {
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    {
        let (mut daemon, _rx) = HotkeyDaemon::new(Box::new(backend));
        daemon.start();
        daemon
            .register(ShortcutBinding::default_quick_ask())
            .expect("register quick ask");
        daemon
            .register(ShortcutBinding::new(
                "focus_main",
                HotkeyAction::FocusMainWindow,
                parse_shortcut("Alt+Space").expect("alt space"),
                "Focus Shale",
            ))
            .expect("register focus");
        assert_eq!(controller.active_bindings().len(), 2);
        // Drop triggers clean shutdown automatically.
    }

    assert!(controller.active_bindings().is_empty());
    assert_eq!(controller.stopped_count(), 1);
    let history = controller.unregister_history();
    assert!(history.contains(&QUICK_ASK_SHORTCUT_ID.to_owned()));
    assert!(history.contains(&"focus_main".to_owned()));

    // Explicit shutdown is idempotent and blocks subsequent registrations.
    let (backend2, controller2) = MockHotkeyBackend::new(Platform::Linux);
    let (mut daemon2, _rx2) = HotkeyDaemon::new(Box::new(backend2));
    daemon2.start();
    daemon2
        .register(ShortcutBinding::default_quick_ask())
        .expect("register");
    daemon2.shutdown().expect("first shutdown");
    daemon2.shutdown().expect("idempotent second shutdown");
    assert_eq!(daemon2.state(), &DaemonState::Stopped);
    assert_eq!(controller2.stopped_count(), 1);
    assert!(matches!(
        daemon2.register(ShortcutBinding::default_quick_ask()),
        Err(HotkeyError::AlreadyStopped)
    ));
}

#[test]
fn daemon_degrades_gracefully_in_headless_and_permission_denied_environments() {
    let headless = HeadlessBackend::for_platform(Platform::Linux);
    let (mut daemon, mut rx) = HotkeyDaemon::new(Box::new(headless));

    let outcome = daemon.start();
    assert!(matches!(
        outcome,
        DaemonStartOutcome::Degraded {
            backend: BackendKind::HeadlessFallback,
            ..
        }
    ));
    assert!(daemon.is_degraded());
    assert!(
        daemon
            .fallback_instructions()
            .is_some_and(|s| s.contains("Ctrl+Shift+Space"))
    );

    let event = rx.try_recv().expect("portal unavailable event");
    assert!(matches!(
        event,
        HotkeyEvent::PortalUnavailable {
            backend: BackendKind::HeadlessFallback,
            ..
        }
    ));

    // Attempting to register while degraded returns non-fatal PortalUnavailable and emits RegistrationFailed.
    let err = daemon
        .register(ShortcutBinding::default_quick_ask())
        .expect_err("degraded registration returns error");
    assert!(matches!(err, HotkeyError::PortalUnavailable { .. }));
    assert!(matches!(
        rx.try_recv(),
        Ok(HotkeyEvent::RegistrationFailed {
            reason: RegistrationFailureReason::BackendUnavailable { .. },
            ..
        })
    ));

    // Simulated permission denial on start also degrades gracefully instead of panicking.
    let (mock_backend, controller) = MockHotkeyBackend::new(Platform::MacOs);
    controller.set_permission_denied_on_start(true);
    let (mut mac_daemon, mut mac_rx) = HotkeyDaemon::new(Box::new(mock_backend));
    let mac_outcome = mac_daemon.start();
    assert!(matches!(mac_outcome, DaemonStartOutcome::Degraded { .. }));
    assert!(
        mac_daemon
            .fallback_instructions()
            .is_some_and(|s| s.contains("Accessibility"))
    );
    assert!(matches!(
        mac_rx.try_recv(),
        Ok(HotkeyEvent::PortalUnavailable { .. })
    ));
}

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
fn x11_macos_and_windows_key_encoders_and_adapters_work_deterministically() {
    let qa = GlobalShortcut::default_quick_ask();

    // X11 spec & LockMask/NumLock encoding.
    let x11_spec = X11KeySpec::from_shortcut(qa);
    assert_eq!(
        x11_spec.modifier_mask,
        X11KeySpec::CONTROL_MASK | X11KeySpec::SHIFT_MASK
    );
    assert_eq!(x11_spec.keysym, 0x0020);
    assert_eq!(x11_spec.ignore_lock_masks.len(), 4);

    // An unreachable X11 display must honestly report Unavailable / PortalUnavailable
    // rather than silently succeeding as a no-op.
    let mut x11_backend = X11Backend::new(SessionEnv {
        x11_display: Some(":99999".to_owned()),
        ..SessionEnv::default()
    });
    assert!(matches!(
        x11_backend.availability(),
        BackendAvailability::Unavailable { .. }
    ));
    let (x11_sink, _x11_rx) = shale_app::hotkey::HotkeyEventSink::channel();
    assert!(matches!(
        x11_backend.start(x11_sink),
        Err(HotkeyError::PortalUnavailable {
            backend: BackendKind::X11,
            ..
        })
    ));
    assert!(matches!(
        x11_backend.register(&ShortcutBinding::default_quick_ask()),
        Err(HotkeyError::PortalUnavailable {
            backend: BackendKind::X11,
            ..
        })
    ));
    x11_backend.stop().expect("x11 stop");

    // macOS Carbon key spec + Accessibility permission / platform honesty.
    let mac_spec = MacOsKeySpec::from_shortcut(qa);
    assert_eq!(mac_spec.virtual_keycode, 0x31); // kVK_Space
    assert_eq!(
        mac_spec.carbon_modifiers,
        MacOsKeySpec::CMD_KEY | MacOsKeySpec::SHIFT_KEY
    );

    let denied_mac = MacOsBackend::with_permission(MacOsPermissionState::Denied);
    assert!(matches!(
        denied_mac.availability(),
        BackendAvailability::Unavailable {
            ref fallback_instructions,
            ..
        } if fallback_instructions.contains("Accessibility")
    ));

    let mut granted_mac = MacOsBackend::with_permission(MacOsPermissionState::Granted);
    let (mac_sink, _mac_rx) = shale_app::hotkey::HotkeyEventSink::channel();
    #[cfg(target_os = "macos")]
    {
        assert_eq!(granted_mac.availability(), BackendAvailability::Available);
        if granted_mac.start(mac_sink).is_ok() {
            let mac_reg = granted_mac
                .register(&ShortcutBinding::default_quick_ask())
                .expect("mac register");
            assert_eq!(
                mac_reg.effective,
                GlobalShortcut::new(Modifiers::SUPER | Modifiers::SHIFT, KeyCode::Space)
            );
            granted_mac.stop().expect("mac stop");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert!(matches!(
            granted_mac.availability(),
            BackendAvailability::Unavailable { .. }
        ));
        assert!(matches!(
            granted_mac.start(mac_sink),
            Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::MacOs,
                ..
            })
        ));
        assert!(matches!(
            granted_mac.register(&ShortcutBinding::default_quick_ask()),
            Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::MacOs,
                ..
            })
        ));
    }

    // Windows RegisterHotKey spec + platform honesty.
    let win_spec = WindowsKeySpec::from_shortcut(qa);
    assert_eq!(win_spec.vk_code, 0x20); // VK_SPACE
    assert_eq!(
        win_spec.mod_flags,
        WindowsKeySpec::MOD_CONTROL | WindowsKeySpec::MOD_SHIFT | WindowsKeySpec::MOD_NOREPEAT
    );

    let mut win_backend = WindowsBackend::with_availability(true);
    let (win_sink, mut win_rx) = shale_app::hotkey::HotkeyEventSink::channel();
    #[cfg(target_os = "windows")]
    {
        let _guard = WINDOWS_HOTKEY_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(win_backend.availability(), BackendAvailability::Available);
        win_backend.start(win_sink).expect("win start");
        win_backend
            .register(&ShortcutBinding::default_quick_ask())
            .expect("win register");
        let atom = win_backend
            .atom_id_for(QUICK_ASK_SHORTCUT_ID)
            .expect("atom id assigned");
        assert!(win_backend.dispatch_wm_hotkey(atom));
        assert!(matches!(
            win_rx.try_recv(),
            Ok(HotkeyEvent::Triggered {
                backend: BackendKind::Windows,
                ..
            })
        ));
        win_backend.stop().expect("win stop");
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = &mut win_rx;
        assert!(matches!(
            win_backend.availability(),
            BackendAvailability::Unavailable { .. }
        ));
        assert!(matches!(
            win_backend.start(win_sink),
            Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::Windows,
                ..
            })
        ));
        assert!(matches!(
            win_backend.register(&ShortcutBinding::default_quick_ask()),
            Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::Windows,
                ..
            })
        ));
    }
}

#[test]
fn daemon_auto_starts_on_register_and_handles_reserved_shortcut_failure_event() {
    let (backend, _controller) = MockHotkeyBackend::new(Platform::Windows);
    let (mut daemon, mut rx) = HotkeyDaemon::new(Box::new(backend));

    // Daemon is initially Idle and auto-starts on first register().
    assert_eq!(daemon.state(), &DaemonState::Idle);
    let reserved = ShortcutBinding::new(
        "bad_reserved",
        HotkeyAction::ToggleQuickAsk,
        parse_shortcut("Alt+F4").expect("alt f4"),
        "Reserved",
    );
    let err = daemon.register(reserved).expect_err("Alt+F4 reserved");
    assert!(matches!(err, HotkeyError::ReservedShortcut { .. }));
    assert!(matches!(
        daemon.state(),
        DaemonState::Running {
            backend: BackendKind::Mock
        }
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(HotkeyEvent::RegistrationFailed {
            reason: RegistrationFailureReason::ReservedBySystem { .. },
            ..
        })
    ));
}

#[test]
fn daemon_unregister_unknown_id_returns_not_registered() {
    let (backend, _controller) = MockHotkeyBackend::new(Platform::Linux);
    let (mut daemon, _rx) = HotkeyDaemon::new(Box::new(backend));
    daemon.start();

    assert_eq!(
        daemon.unregister("nonexistent"),
        Err(HotkeyError::NotRegistered {
            id: "nonexistent".to_owned()
        })
    );
    assert!(matches!(
        daemon.rebind("nonexistent", GlobalShortcut::default_quick_ask()),
        Err(HotkeyError::NotRegistered { .. })
    ));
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
fn x11_backend_reports_unavailable_when_display_missing() {
    let x11_headless = X11Backend::new(SessionEnv::default());
    let (mut daemon, mut rx) = HotkeyDaemon::new(Box::new(x11_headless));
    let outcome = daemon.start();
    assert!(matches!(
        outcome,
        DaemonStartOutcome::Degraded {
            backend: BackendKind::X11,
            ..
        }
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(HotkeyEvent::PortalUnavailable {
            backend: BackendKind::X11,
            ..
        })
    ));
}

#[test]
fn windows_backend_rejects_duplicate_registration_and_degrades_when_station_missing() {
    #[cfg(target_os = "windows")]
    {
        let _guard = WINDOWS_HOTKEY_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut win_backend = WindowsBackend::with_availability(true);
        let (sink, _rx) = shale_app::hotkey::HotkeyEventSink::channel();
        win_backend.start(sink).expect("win start");
        win_backend
            .register(&ShortcutBinding::default_quick_ask())
            .expect("first register");
        assert!(matches!(
            win_backend.register(&ShortcutBinding::new(
                "second",
                HotkeyAction::NewConversation,
                parse_shortcut("Ctrl+Shift+Space").expect("dup"),
                "Second"
            )),
            Err(HotkeyError::Conflict { .. })
        ));
        win_backend.stop().expect("win stop");
    }

    let unavailable_win = WindowsBackend::with_availability(false);
    let (mut daemon, mut rx) = HotkeyDaemon::new(Box::new(unavailable_win));
    assert!(matches!(
        daemon.start(),
        DaemonStartOutcome::Degraded {
            backend: BackendKind::Windows,
            ..
        }
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(HotkeyEvent::PortalUnavailable {
            backend: BackendKind::Windows,
            ..
        })
    ));
}

#[test]
fn modifiers_bitwise_and_helper_operations() {
    let mut mods = Modifiers::empty();
    assert!(mods.is_empty());
    assert!(!mods.has_primary_modifier());

    mods |= Modifiers::SHIFT;
    assert!(!mods.has_primary_modifier());

    mods.insert(Modifiers::CMD_OR_CTRL);
    assert!(mods.has_primary_modifier());
    assert!(mods.contains(Modifiers::SHIFT));
    assert_eq!(mods & Modifiers::SHIFT, Modifiers::SHIFT);

    let combined = mods.union(Modifiers::ALT);
    assert!(combined.contains(Modifiers::ALT | Modifiers::SHIFT | Modifiers::CMD_OR_CTRL));

    mods.remove(Modifiers::SHIFT);
    assert!(!mods.contains(Modifiers::SHIFT));
    assert_eq!(mods.bits(), Modifiers::CMD_OR_CTRL.bits());
}

#[test]
fn daemon_rebind_noop_and_conflict_preserves_both_bindings() {
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    let (mut daemon, mut rx) = HotkeyDaemon::new(Box::new(backend));
    daemon.start();

    let qa = daemon
        .register(ShortcutBinding::default_quick_ask())
        .expect("register quick ask");
    let alt_k = parse_shortcut("Alt+K").expect("alt k");
    daemon
        .register(ShortcutBinding::new(
            "focus_window",
            HotkeyAction::FocusMainWindow,
            alt_k,
            "Focus Window",
        ))
        .expect("register focus");

    // Rebinding to the same effective shortcut is a clean no-op.
    let same = daemon
        .rebind(
            QUICK_ASK_SHORTCUT_ID,
            parse_shortcut("Ctrl+Shift+Space").expect("ctrl shift space"),
        )
        .expect("noop rebind");
    assert_eq!(same.effective, qa.effective);
    assert!(controller.unregister_history().is_empty());

    // Rebinding quick ask to Alt+K must fail with Conflict while keeping both bindings intact.
    let err = daemon
        .rebind(QUICK_ASK_SHORTCUT_ID, alt_k)
        .expect_err("rebind collision");
    assert!(matches!(
        err,
        HotkeyError::Conflict {
            conflicting_id: Some(ref existing),
            ..
        } if existing == "focus_window"
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(HotkeyEvent::RegistrationFailed { .. })
    ));
    assert_eq!(daemon.registered_shortcuts().len(), 2);
    assert_eq!(
        daemon
            .get_binding(QUICK_ASK_SHORTCUT_ID)
            .expect("still registered")
            .effective,
        qa.effective
    );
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
fn error_and_metadata_display_strings_are_clear_and_non_empty() {
    let parse_errors = [
        ShortcutParseError::Empty,
        ShortcutParseError::EmptyToken,
        ShortcutParseError::DuplicateModifier("Ctrl".to_owned()),
        ShortcutParseError::MultipleKeys("B".to_owned()),
        ShortcutParseError::MissingKey,
        ShortcutParseError::MissingModifier,
        ShortcutParseError::UnknownToken("Foo".to_owned()),
        ShortcutParseError::MalformedXdgTrigger("<Bad".to_owned()),
    ];
    for err in parse_errors {
        assert!(!err.to_string().is_empty());
    }

    let qa = GlobalShortcut::default_quick_ask();
    let hotkey_errors = [
        HotkeyError::from(ShortcutParseError::Empty),
        HotkeyError::Conflict {
            id: "a".to_owned(),
            shortcut: qa,
            conflicting_id: Some("b".to_owned()),
            detail: "duplicate".to_owned(),
        },
        HotkeyError::Conflict {
            id: "a".to_owned(),
            shortcut: qa,
            conflicting_id: None,
            detail: "external".to_owned(),
        },
        HotkeyError::ReservedShortcut {
            shortcut: qa,
            reason: "reserved".to_owned(),
        },
        HotkeyError::UnsafeGlobalShortcut {
            shortcut: qa,
            reason: "unsafe".to_owned(),
        },
        HotkeyError::DuplicateId { id: "a".to_owned() },
        HotkeyError::NotRegistered { id: "a".to_owned() },
        HotkeyError::PermissionDenied {
            backend: BackendKind::MacOs,
            detail: "denied".to_owned(),
            fallback_instructions: "enable in settings".to_owned(),
        },
        HotkeyError::PortalUnavailable {
            backend: BackendKind::WaylandXdgPortal,
            reason: "missing".to_owned(),
            fallback_instructions: "install portal".to_owned(),
        },
        HotkeyError::BackendFailure {
            backend: BackendKind::X11,
            detail: "disconnected".to_owned(),
        },
        HotkeyError::AlreadyStopped,
    ];
    for err in hotkey_errors {
        assert!(!err.to_string().is_empty());
    }

    assert_eq!(Platform::MacOs.display_name(), "macOS");
    assert_eq!(Platform::Windows.display_name(), "Windows");
    assert_eq!(Platform::Linux.display_name(), "Linux");
    assert!(
        !HotkeyAction::Custom("RunPrompt".to_owned())
            .default_description()
            .is_empty()
    );
}

#[test]
fn default_daemon_starts_non_fatally_on_host_environment() {
    let (mut daemon, _rx) = HotkeyDaemon::with_default_backend();
    let outcome = daemon.start();
    match outcome {
        DaemonStartOutcome::Active { .. } => {
            assert!(!daemon.is_degraded());
        }
        DaemonStartOutcome::Degraded {
            ref reason,
            ref fallback_instructions,
            ..
        } => {
            assert!(daemon.is_degraded());
            assert!(!reason.is_empty());
            assert!(!fallback_instructions.is_empty());
        }
    }
    daemon.shutdown().expect("clean shutdown");
}

#[test]
fn start_with_quick_ask_registers_default_binding_and_bridges_to_core_event() {
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    let (mut daemon, mut rx) = HotkeyDaemon::new(Box::new(backend));

    let outcome = daemon.start_with_quick_ask();
    assert_eq!(
        outcome,
        DaemonStartOutcome::Active {
            backend: BackendKind::Mock,
        }
    );
    assert!(daemon.get_binding(QUICK_ASK_SHORTCUT_ID).is_some());
    assert_eq!(controller.active_bindings().len(), 1);

    assert!(controller.simulate_trigger(QUICK_ASK_SHORTCUT_ID, Some(42)));
    let hotkey_event = rx.try_recv().expect("triggered hotkey event");
    let core_event = shale_app::hotkey_event_to_core_event(hotkey_event);
    assert_eq!(core_event, Some(shale_core::CoreEvent::QuickAskTriggered));

    daemon.shutdown().expect("clean shutdown");
    assert_eq!(daemon.state(), &DaemonState::Stopped);
    assert!(controller.active_bindings().is_empty());
}

#[test]
fn hotkey_event_to_core_event_maps_failures_and_degraded_events_honestly() {
    let qa = GlobalShortcut::default_quick_ask();

    // Registration failure produces an actionable Warning notification.
    let failure = HotkeyEvent::RegistrationFailed {
        id: QUICK_ASK_SHORTCUT_ID.to_owned(),
        shortcut: qa,
        reason: RegistrationFailureReason::Conflict {
            existing_id: None,
            detail: "already grabbed by desktop".to_owned(),
        },
        fallback_instructions: "Use Ctrl+Shift+Space inside Shale.".to_owned(),
    };
    let mapped = shale_app::hotkey_event_to_core_event(failure);
    assert!(matches!(
        mapped,
        Some(shale_core::CoreEvent::Notification {
            level: shale_core::NotificationLevel::Warning,
            ref title,
            ref message,
        }) if title.contains("Global Hotkey")
            && message.contains("already grabbed by desktop")
            && message.contains("Use Ctrl+Shift+Space inside Shale.")
    ));

    // PortalUnavailable is logged without spamming a startup notification.
    let unavailable = HotkeyEvent::PortalUnavailable {
        backend: BackendKind::HeadlessFallback,
        reason: "headless".to_owned(),
        fallback_instructions: "Use in-app shortcut.".to_owned(),
    };
    assert_eq!(shale_app::hotkey_event_to_core_event(unavailable), None);

    // Non-QuickAsk actions do not trigger Quick Ask.
    let other_action = HotkeyEvent::Triggered {
        id: "focus".to_owned(),
        action: HotkeyAction::FocusMainWindow,
        shortcut: qa,
        backend: BackendKind::Mock,
        timestamp_ms: None,
    };
    assert_eq!(shale_app::hotkey_event_to_core_event(other_action), None);
}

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
