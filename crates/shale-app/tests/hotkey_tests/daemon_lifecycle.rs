use super::*;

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
            .is_some_and(|s| s.contains("Grant the permission"))
    );
    assert!(matches!(
        mac_rx.try_recv(),
        Ok(HotkeyEvent::PortalUnavailable { .. })
    ));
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
