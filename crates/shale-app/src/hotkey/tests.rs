//! Inline unit tests for macOS Carbon dispatch and Windows worker queue internals.

use std::collections::BTreeMap;
use std::sync::{Mutex, mpsc as std_mpsc};

use super::macos::{
    MacOsKeyLevel, carbon_registration_error, resolve_vk_on_layout as resolve_macos_vk,
};
use super::win_queue::{
    ERROR_HOTKEY_ALREADY_REGISTERED, WinCommand, WindowsSharedState, dispatch_wm_hotkey,
    drain_commands, drain_registered_atoms, enqueue_and_post,
};
use super::windows::resolve_vk_on_layout;
use super::x11::X11Keymap;
use super::{
    BackendKind, CARBON_EVENT_NOT_HANDLED_ERR, CARBON_HOT_KEY_SIGNATURE, CARBON_NO_ERR,
    GlobalShortcut, HotkeyAction, HotkeyError, HotkeyEvent, HotkeyEventSink, KeyCode, Platform,
    QUICK_ASK_SHORTCUT_ID, RegisteredShortcut, WindowsKeySpec, X11KeySpec,
    dispatch_macos_carbon_hotkey, parse_shortcut,
};

fn sample_registered(backend: BackendKind, platform: Platform) -> RegisteredShortcut {
    let requested = GlobalShortcut::default_quick_ask();
    RegisteredShortcut {
        id: QUICK_ASK_SHORTCUT_ID.to_owned(),
        action: HotkeyAction::ToggleQuickAsk,
        requested,
        effective: requested.normalize_for_platform(platform),
        description: "Toggle Shale Quick Ask".to_owned(),
        backend,
        portal_trigger_description: None,
    }
}

#[test]
fn macos_carbon_dispatch_returns_event_not_handled_for_foreign_or_unknown_hotkeys() {
    let (sink, mut rx) = HotkeyEventSink::channel();
    let mut by_carbon_id = BTreeMap::new();
    let entry = sample_registered(BackendKind::MacOs, Platform::MacOs);
    by_carbon_id.insert(42, entry.clone());

    // Foreign Carbon signature must return eventNotHandledErr (-9874) and emit nothing.
    let foreign_sig = u32::from_be_bytes(*b"OTHR");
    assert_eq!(
        dispatch_macos_carbon_hotkey(foreign_sig, 42, &by_carbon_id, &sink),
        CARBON_EVENT_NOT_HANDLED_ERR
    );
    assert!(rx.try_recv().is_err());

    // Matching Shale signature with unknown ID must also return eventNotHandledErr (-9874).
    assert_eq!(
        dispatch_macos_carbon_hotkey(CARBON_HOT_KEY_SIGNATURE, 999, &by_carbon_id, &sink),
        CARBON_EVENT_NOT_HANDLED_ERR
    );
    assert!(rx.try_recv().is_err());

    // Matching Shale signature and registered ID must return noErr (0) and emit Triggered.
    assert_eq!(
        dispatch_macos_carbon_hotkey(CARBON_HOT_KEY_SIGNATURE, 42, &by_carbon_id, &sink),
        CARBON_NO_ERR
    );
    assert_eq!(
        rx.try_recv().ok(),
        Some(HotkeyEvent::Triggered {
            id: entry.id,
            action: entry.action,
            shortcut: entry.effective,
            backend: BackendKind::MacOs,
            timestamp_ms: None,
        })
    );
}

#[test]
fn windows_queue_removes_orphaned_command_when_post_fails() {
    let (sink, _rx) = HotkeyEventSink::channel();
    let shared = Mutex::new(WindowsSharedState::new(sink));
    let entry = sample_registered(BackendKind::Windows, Platform::Windows);
    let spec = WindowsKeySpec::from_shortcut(entry.effective);

    let (reply_tx, _reply_rx) = std_mpsc::sync_channel::<Result<(), HotkeyError>>(1);
    let posted = enqueue_and_post(
        &shared,
        move |cmd_seq| WinCommand::Register {
            cmd_seq,
            atom_id: 7,
            spec,
            entry,
            reply: reply_tx,
        },
        || false,
    );
    assert!(!posted);

    // Failed post must not leave an orphaned command in the queue.
    assert!(shared.lock().expect("lock").commands.is_empty());

    let mut register_calls = 0usize;
    drain_commands(
        &shared,
        |_, _| {
            register_calls += 1;
            Ok(())
        },
        |_| {},
    );
    assert_eq!(register_calls, 0);
    assert!(shared.lock().expect("lock").registered.is_empty());
}

#[test]
fn windows_worker_inserts_registered_before_reply_preventing_race_and_timeout_leak() {
    let (sink, mut rx) = HotkeyEventSink::channel();
    let shared = Mutex::new(WindowsSharedState::new(sink));
    let entry = sample_registered(BackendKind::Windows, Platform::Windows);
    let spec = WindowsKeySpec::from_shortcut(entry.effective);

    // Simulate caller dropping reply_rx (e.g., recv_timeout elapsed) before worker finishes.
    let (reply_tx, reply_rx) = std_mpsc::sync_channel::<Result<(), HotkeyError>>(1);
    drop(reply_rx);

    let posted = enqueue_and_post(
        &shared,
        move |cmd_seq| WinCommand::Register {
            cmd_seq,
            atom_id: 11,
            spec,
            entry,
            reply: reply_tx,
        },
        || true,
    );
    assert!(posted);

    // Worker executes RegisterHotKey and records atom_id in shared.registered immediately.
    drain_commands(&shared, |_atom, _spec| Ok(()), |_| {});

    // Immediate WM_HOTKEY dispatch succeeds without waiting on caller thread.
    assert!(dispatch_wm_hotkey(&shared, 11, Some(1234)));
    assert!(matches!(
        rx.try_recv(),
        Ok(HotkeyEvent::Triggered {
            backend: BackendKind::Windows,
            timestamp_ms: Some(1234),
            ..
        })
    ));

    // Even though the caller dropped reply_rx (timeout), stop() still sees atom 11 for cleanup.
    assert_eq!(drain_registered_atoms(&shared), vec![11]);
}

#[test]
fn windows_worker_conflict_does_not_insert_into_registered() {
    let (sink, _rx) = HotkeyEventSink::channel();
    let shared = Mutex::new(WindowsSharedState::new(sink));
    let entry = sample_registered(BackendKind::Windows, Platform::Windows);
    let spec = WindowsKeySpec::from_shortcut(entry.effective);

    let (reply_tx, reply_rx) = std_mpsc::sync_channel::<Result<(), HotkeyError>>(1);
    let posted = enqueue_and_post(
        &shared,
        move |cmd_seq| WinCommand::Register {
            cmd_seq,
            atom_id: 15,
            spec,
            entry,
            reply: reply_tx,
        },
        || true,
    );
    assert!(posted);

    drain_commands(
        &shared,
        |_atom, _spec| Err(ERROR_HOTKEY_ALREADY_REGISTERED),
        |_| {},
    );

    let reply = reply_rx.try_recv().expect("conflict reply");
    assert!(matches!(reply, Err(HotkeyError::Conflict { .. })));
    assert!(shared.lock().expect("lock").registered.is_empty());
}

#[test]
fn windows_worker_unregister_and_failed_post_cleanup() {
    let (sink, _rx) = HotkeyEventSink::channel();
    let shared = Mutex::new(WindowsSharedState::new(sink));

    // Failed post for Unregister must remove the orphaned command.
    let (reply_tx, _reply_rx) = std_mpsc::sync_channel::<()>(1);
    let posted = enqueue_and_post(
        &shared,
        move |cmd_seq| WinCommand::Unregister {
            cmd_seq,
            atom_id: 21,
            reply: reply_tx,
        },
        || false,
    );
    assert!(!posted);
    assert!(shared.lock().expect("lock").commands.is_empty());

    // Successful post for Unregister invokes unregister_fn and sends reply.
    let (reply_tx, reply_rx) = std_mpsc::sync_channel::<()>(1);
    let posted = enqueue_and_post(
        &shared,
        move |cmd_seq| WinCommand::Unregister {
            cmd_seq,
            atom_id: 21,
            reply: reply_tx,
        },
        || true,
    );
    assert!(posted);

    let mut unregistered = Vec::new();
    drain_commands(&shared, |_, _| Ok(()), |atom_id| unregistered.push(atom_id));
    assert_eq!(unregistered, vec![21]);
    reply_rx.try_recv().expect("unregister reply");
}

#[test]
fn deferred_hotkey_daemon_spawn_error_emits_one_actionable_fallback_event() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::{
        DaemonStartOutcome, DeferredHotkeyDaemon, MockHotkeyBackend, RegistrationFailureReason,
        hotkey_event_to_core_event,
    };

    let factory_called = Arc::new(AtomicBool::new(false));
    let factory_flag = Arc::clone(&factory_called);

    let (deferred, mut rx) = DeferredHotkeyDaemon::spawn_configured(
        move || {
            factory_flag.store(true, Ordering::SeqCst);
            let (backend, _) = MockHotkeyBackend::new(Platform::current());
            Box::new(backend)
        },
        shale_core::DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT,
        |_task| {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "simulated OS thread spawn refusal",
            ))
        },
    );

    assert!(
        !factory_called.load(Ordering::SeqCst),
        "backend factory must not execute when OS thread spawn fails"
    );
    assert!(deferred.is_stopped());
    assert!(!deferred.is_ready());

    let outcome = deferred
        .try_outcome()
        .expect("spawn error should record degraded outcome");
    let expected_fallback = match &outcome {
        DaemonStartOutcome::Degraded {
            backend,
            reason,
            fallback_instructions,
        } => {
            assert_eq!(*backend, BackendKind::HeadlessFallback);
            assert!(
                reason.contains("simulated OS thread spawn refusal"),
                "unexpected degraded reason: {reason}"
            );
            assert!(
                fallback_instructions.contains("shale --quick-ask"),
                "expected actionable fallback instructions, got: {fallback_instructions}"
            );
            fallback_instructions.clone()
        }
        other => panic!("expected Degraded outcome on spawn error, got {other:?}"),
    };
    assert_eq!(
        deferred.wait_ready_timeout(Duration::from_millis(50)),
        Some(outcome)
    );

    // Desktop UI listener consumes `hotkey_rx` via `hotkey_event_to_core_event`
    // and must receive exactly one actionable fallback notification.
    let event = rx
        .try_recv()
        .expect("spawn failure must emit an actionable fallback event on hotkey_rx");
    assert!(matches!(
        &event,
        HotkeyEvent::RegistrationFailed {
            id,
            shortcut,
            reason: RegistrationFailureReason::BackendUnavailable { detail },
            fallback_instructions,
        } if id == QUICK_ASK_SHORTCUT_ID
            && *shortcut == GlobalShortcut::default_quick_ask().normalize_for_platform(Platform::current())
            && detail.contains("simulated OS thread spawn refusal")
            && fallback_instructions == &expected_fallback
    ));

    let core_event = hotkey_event_to_core_event(event)
        .expect("spawn failure event must map to a user-visible UI notification");
    assert!(matches!(
        core_event,
        shale_core::CoreEvent::Notification {
            level: shale_core::NotificationLevel::Warning,
            ref title,
            ref message,
        } if title == "Global Hotkey Unavailable"
            && message.contains("simulated OS thread spawn refusal")
            && message.contains(&expected_fallback)
    ));

    // No duplicate events and no leaked sender keeping `hotkey_rx` open.
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
    ));
    assert_eq!(
        deferred.shutdown_and_wait(Duration::from_millis(50)),
        Ok(true)
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn deferred_hotkey_daemon_spawn_default_available_on_non_macos() {
    use std::sync::Arc;

    use super::DeferredHotkeyDaemon;

    let _ctor: fn() -> (
        Arc<DeferredHotkeyDaemon>,
        tokio::sync::mpsc::Receiver<HotkeyEvent>,
    ) = DeferredHotkeyDaemon::spawn_default;
}

/// Issue #292: holding the shortcut while the UI is busy must not use up the queue, so
/// that a failed registration is still reported.
#[test]
fn repeated_presses_leave_room_for_a_failure() {
    let (sink, mut rx) = HotkeyEventSink::channel();
    let shortcut = GlobalShortcut::default_quick_ask();
    for _ in 0..1_000 {
        assert!(sink.emit(HotkeyEvent::Triggered {
            id: QUICK_ASK_SHORTCUT_ID.to_owned(),
            action: HotkeyAction::ToggleQuickAsk,
            shortcut,
            backend: BackendKind::Mock,
            timestamp_ms: None,
        }));
    }
    let failure = HotkeyEvent::PortalUnavailable {
        backend: BackendKind::Mock,
        reason: "gone".to_owned(),
        fallback_instructions: String::new(),
    };
    assert!(sink.emit(failure.clone()));
    let waiting: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(waiting.len() <= 64, "{} events wait", waiting.len());
    assert_eq!(waiting.last(), Some(&failure));

    drop(rx);
    assert!(!sink.emit(failure), "the receiver is gone");
}

#[test]
fn macos_refusal_of_option_only_shortcuts_says_what_to_change() {
    let event_internal_err = -9868;
    for raw in ["Alt+Space", "Alt+Shift+A"] {
        let shortcut = parse_shortcut(raw).expect(raw);
        let message = carbon_registration_error(shortcut, event_internal_err).to_string();
        assert!(message.contains("Add ⌘ or ⌃"), "{message}");
        assert!(!message.contains("OSStatus"), "{message}");
    }
    let other = carbon_registration_error(GlobalShortcut::default_quick_ask(), event_internal_err);
    assert!(matches!(other, HotkeyError::BackendFailure { .. }));
}

#[test]
fn windows_punctuation_follows_the_keyboard_layout() {
    // What `VkKeyScanExW` returns for a German layout.
    let german = |character: u16| match u8::try_from(character).unwrap() {
        b'-' => 0x00bd,
        b'.' => 0x00be,
        b'/' => 0x0137, // Shift+7
        b'[' => 0x0638, // AltGr+8
        b'`' => -1,
        other => panic!("unexpected lookup of {}", char::from(other)),
    };
    assert_eq!(resolve_vk_on_layout(KeyCode::Minus, german), Ok(0xbd));
    assert_eq!(resolve_vk_on_layout(KeyCode::Period, german), Ok(0xbe));
    for key in [KeyCode::Slash, KeyCode::BracketLeft] {
        let err = resolve_vk_on_layout(key, german).unwrap_err();
        assert!(err.contains("Shift or AltGr"), "{err}");
    }
    let err = resolve_vk_on_layout(KeyCode::Backquote, german).unwrap_err();
    assert!(err.contains("has no '`' key"), "{err}");

    // Letters, digits, and named keys do not depend on the layout.
    let no_lookup = |_| panic!("no lookup expected");
    assert_eq!(resolve_vk_on_layout(KeyCode::Q, no_lookup), Ok(0x51));
    assert_eq!(resolve_vk_on_layout(KeyCode::Digit7, no_lookup), Ok(0x37));
    assert_eq!(resolve_vk_on_layout(KeyCode::Space, no_lookup), Ok(0x20));
}

#[test]
fn macos_characters_follow_the_keyboard_layout() {
    use MacOsKeyLevel::{Option as Alt, Plain, Shift};

    // Part of the German layout, as `UCKeyTranslate` reports it.
    let german = |vk: u16, level: MacOsKeyLevel| match (vk, level) {
        (0x06, Plain) => Some('y'),
        (0x10, Plain) => Some('z'),
        (0x1a, Plain) | (0x59, Plain) => Some('7'), // main block and keypad
        (0x1a, Shift) => Some('/'),
        (0x17, Alt) => Some('['),
        (0x1b, Plain) => Some('ß'),
        (0x2c, Plain) => Some('-'),
        _ => None,
    };
    // On a US keyboard, Z is 0x06 and the minus key is 0x1b.
    assert_eq!(resolve_macos_vk(KeyCode::Z, german), Ok(Some(0x10)));
    assert_eq!(resolve_macos_vk(KeyCode::Minus, german), Ok(Some(0x2c)));
    assert_eq!(resolve_macos_vk(KeyCode::Digit7, german), Ok(Some(0x1a)));
    for key in [KeyCode::Slash, KeyCode::BracketLeft] {
        let err = resolve_macos_vk(key, german).unwrap_err();
        assert!(err.contains("⇧ or ⌥"), "{err}");
    }
    assert_eq!(resolve_macos_vk(KeyCode::Backquote, german), Ok(None));

    // Two keys with the same character do not say which one was pressed.
    let twice = |vk: u16, _| matches!(vk, 0x2a | 0x32).then_some('/');
    let err = resolve_macos_vk(KeyCode::Slash, twice).unwrap_err();
    assert!(err.contains("more than one '/' key"), "{err}");

    // Keys without a character have the same code on every layout.
    let no_lookup = |_, _| panic!("no lookup expected");
    assert_eq!(resolve_macos_vk(KeyCode::Space, no_lookup), Ok(Some(0x31)));
    assert_eq!(resolve_macos_vk(KeyCode::F5, no_lookup), Ok(Some(0x60)));
}

fn keysym(raw: &str) -> u32 {
    X11KeySpec::from_shortcut(parse_shortcut(raw).expect(raw)).keysym
}

#[test]
fn x11_keymap_change_moves_keycodes_and_num_lock() {
    const NUM_LOCK: u32 = 0xff7f;
    let (k, t) = (keysym("Ctrl+K"), keysym("Ctrl+T"));
    // Keycodes 44, 45, and 46 with one layout.
    let us = X11Keymap {
        min_keycode: 44,
        keys: vec![
            vec![vec![k, 0x4b]],
            vec![vec![t, 0x54]],
            vec![vec![NUM_LOCK]],
        ],
        // Two keycodes for each of the eight modifiers, with NumLock on Mod2.
        modifier_keycodes: vec![0, 0, 0, 0, 0, 0, 0, 0, 46, 0, 0, 0, 0, 0, 0, 0],
    };
    assert_eq!(us.resolve_keycodes(k, "K", 0), Ok(vec![44]));
    assert_eq!(us.num_lock_mask(), X11KeySpec::MOD2_MASK);

    // The other layout swaps both letters, and NumLock moves to Mod3.
    let changed = X11Keymap {
        keys: vec![
            vec![vec![t, 0x54]],
            vec![vec![k, 0x4b]],
            vec![vec![NUM_LOCK]],
        ],
        modifier_keycodes: vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 46, 0, 0, 0, 0],
        ..us
    };
    assert_ne!(us, changed);
    assert_eq!(changed.resolve_keycodes(k, "K", 0), Ok(vec![45]));
    assert_eq!(changed.num_lock_mask(), 1 << 5);
    let spec = X11KeySpec::from_shortcut(parse_shortcut("Ctrl+Shift+K").unwrap())
        .with_num_lock_mask(changed.num_lock_mask());
    let mask = X11KeySpec::CONTROL_MASK | X11KeySpec::SHIFT_MASK;
    assert_eq!(
        spec.ignore_lock_masks,
        [mask, mask | 2, mask | 1 << 5, mask | 2 | 1 << 5]
    );

    let without_num_lock = X11Keymap {
        modifier_keycodes: Vec::new(),
        ..us
    };
    assert_eq!(without_num_lock.num_lock_mask(), 0);
}

#[test]
fn x11_grabs_only_a_key_that_types_the_character_without_modifiers() {
    let (minus, slash, bracket, seven) = (
        keysym("Alt+-"),
        keysym("Alt+/"),
        keysym("Alt+["),
        keysym("Alt+7"),
    );
    const SHARP_S: u32 = 0xdf;
    // Three keys of a US keyboard, with a German layout as the second group.
    let keymap = X11Keymap {
        min_keycode: 16,
        keys: vec![
            vec![vec![seven, 0x26], vec![seven, slash, 0x7b]],
            vec![vec![minus, 0x5f], vec![SHARP_S, 0x3f, 0x5c]],
            vec![vec![slash, 0x3f], vec![minus, 0x5f]],
            vec![vec![bracket, 0x7b], vec![0xfc, 0xdc]],
            vec![vec![0x38, 0x2a], vec![0x38, 0x28, bracket]],
        ],
        modifier_keycodes: Vec::new(),
    };
    assert_eq!(keymap.resolve_keycodes(minus, "-", 0), Ok(vec![17]));
    assert_eq!(keymap.resolve_keycodes(minus, "-", 1), Ok(vec![18]));
    assert_eq!(keymap.resolve_keycodes(slash, "/", 0), Ok(vec![18]));
    // Shift+7 and AltGr+8. The keys that US would use type other characters.
    for (keysym, name) in [(slash, "/"), (bracket, "[")] {
        let err = keymap.resolve_keycodes(keysym, name, 1).unwrap_err();
        assert!(err.contains("Shift or AltGr"), "{err}");
    }
    let err = keymap
        .resolve_keycodes(keysym("Alt+`"), "`", 1)
        .unwrap_err();
    assert!(err.contains("has no '`' key"), "{err}");

    // GPUI does not report AltGr, so a second key that needs it is a doubt.
    let mut doubtful = keymap;
    doubtful.keys.push(vec![vec![0x75, 0x55, seven]]);
    let err = doubtful.resolve_keycodes(seven, "7", 0).unwrap_err();
    assert!(err.contains("more than one key for '7'"), "{err}");

    // A Cyrillic layout is active, and the letter comes from the other one.
    let (k, cyrillic) = (keysym("Alt+K"), 0x6cc);
    let mixed = X11Keymap {
        min_keycode: 45,
        keys: vec![vec![vec![cyrillic], vec![k, 0x4b]]],
        modifier_keycodes: Vec::new(),
    };
    assert_eq!(mixed.resolve_keycodes(k, "K", 0), Ok(vec![45]));
}
