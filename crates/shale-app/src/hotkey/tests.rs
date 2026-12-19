//! Inline unit tests for macOS Carbon dispatch and Windows worker queue internals.

use std::collections::BTreeMap;
use std::sync::{Mutex, mpsc as std_mpsc};

use super::win_queue::{
    ERROR_HOTKEY_ALREADY_REGISTERED, WinCommand, WindowsSharedState, dispatch_wm_hotkey,
    drain_commands, drain_registered_atoms, enqueue_and_post,
};
use super::{
    BackendKind, CARBON_EVENT_NOT_HANDLED_ERR, CARBON_HOT_KEY_SIGNATURE, CARBON_NO_ERR,
    GlobalShortcut, HotkeyAction, HotkeyError, HotkeyEvent, HotkeyEventSink, Platform,
    QUICK_ASK_SHORTCUT_ID, RegisteredShortcut, WindowsKeySpec, dispatch_macos_carbon_hotkey,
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
fn hotkey_event_sink_drops_excess_events_without_blocking_when_full() {
    let (sink, mut rx) = HotkeyEventSink::channel_with_capacity(4);
    let shortcut = GlobalShortcut::default_quick_ask();

    for i in 0..4u64 {
        assert!(sink.emit(HotkeyEvent::Triggered {
            id: QUICK_ASK_SHORTCUT_ID.to_owned(),
            action: HotkeyAction::ToggleQuickAsk,
            shortcut,
            backend: BackendKind::Mock,
            timestamp_ms: Some(i),
        }));
    }

    // Channel is now full: subsequent emits must return false immediately without blocking.
    assert!(!sink.emit(HotkeyEvent::Triggered {
        id: QUICK_ASK_SHORTCUT_ID.to_owned(),
        action: HotkeyAction::ToggleQuickAsk,
        shortcut,
        backend: BackendKind::Mock,
        timestamp_ms: Some(99),
    }));

    for expected in 0..4u64 {
        assert!(matches!(
            rx.try_recv(),
            Ok(HotkeyEvent::Triggered {
                timestamp_ms: Some(ts),
                ..
            }) if ts == expected
        ));
    }
    assert!(rx.try_recv().is_err());
}
