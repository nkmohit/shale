use super::*;

/// Whether a test may register a real system-wide shortcut. Only CI does.
///
/// On Windows a registration is exclusive: with Shale open the test would fail, and a Shale that
/// starts during the test could not get its shortcut. macOS lets several programs share one, but a
/// test run on a developer's Mac should not listen for a real shortcut either.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn registers_real_shortcuts() -> bool {
    std::env::var_os("CI").is_some()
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
        let _guard = NATIVE_HOTKEY_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(granted_mac.availability(), BackendAvailability::Available);
        if granted_mac.start(mac_sink).is_ok() {
            if registers_real_shortcuts() {
                let mac_reg = granted_mac
                    .register(&ShortcutBinding::default_quick_ask())
                    .expect("mac register");
                assert_eq!(
                    mac_reg.effective,
                    GlobalShortcut::new(Modifiers::SUPER | Modifiers::SHIFT, KeyCode::Space)
                );
            }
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
        let _guard = NATIVE_HOTKEY_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(win_backend.availability(), BackendAvailability::Available);
        win_backend.start(win_sink).expect("win start");
        if registers_real_shortcuts() {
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
        }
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
        let _guard = NATIVE_HOTKEY_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut win_backend = WindowsBackend::with_availability(true);
        let (sink, _rx) = shale_app::hotkey::HotkeyEventSink::channel();
        win_backend.start(sink).expect("win start");
        if registers_real_shortcuts() {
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
        }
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
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let _guard = NATIVE_HOTKEY_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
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
