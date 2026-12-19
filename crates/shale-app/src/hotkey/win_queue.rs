//! Cross-platform command queue and dispatch state for the Windows `RegisterHotKey` worker.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, mpsc as std_mpsc};

use super::windows::WindowsKeySpec;
use super::{BackendKind, HotkeyError, HotkeyEvent, HotkeyEventSink, RegisteredShortcut};

pub(super) const ERROR_HOTKEY_ALREADY_REGISTERED: u32 = 1409;

pub(super) enum WinCommand {
    Register {
        cmd_seq: u64,
        atom_id: i32,
        spec: WindowsKeySpec,
        entry: RegisteredShortcut,
        reply: std_mpsc::SyncSender<Result<(), HotkeyError>>,
    },
    Unregister {
        cmd_seq: u64,
        atom_id: i32,
        reply: std_mpsc::SyncSender<()>,
    },
}

impl WinCommand {
    pub(super) fn seq(&self) -> u64 {
        match self {
            Self::Register { cmd_seq, .. } | Self::Unregister { cmd_seq, .. } => *cmd_seq,
        }
    }
}

pub(super) struct WindowsSharedState {
    pub(super) sink: HotkeyEventSink,
    pub(super) registered: BTreeMap<String, (i32, WindowsKeySpec, RegisteredShortcut)>,
    pub(super) commands: VecDeque<WinCommand>,
    pub(super) next_cmd_seq: u64,
}

impl WindowsSharedState {
    pub(super) fn new(sink: HotkeyEventSink) -> Self {
        Self {
            sink,
            registered: BTreeMap::new(),
            commands: VecDeque::new(),
            next_cmd_seq: 1,
        }
    }
}

/// Enqueues a [`WinCommand`] and notifies the worker thread via `post_fn`.
/// If `post_fn` fails (`false`), removes the exact command from the queue
/// so it is never left orphaned for a subsequent wakeup.
pub(super) fn enqueue_and_post(
    shared: &Mutex<WindowsSharedState>,
    make_cmd: impl FnOnce(u64) -> WinCommand,
    post_fn: impl FnOnce() -> bool,
) -> bool {
    let cmd_seq = {
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        let seq = guard.next_cmd_seq;
        guard.next_cmd_seq = guard.next_cmd_seq.wrapping_add(1).max(1);
        guard.commands.push_back(make_cmd(seq));
        seq
    };
    if !post_fn() {
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.commands.retain(|cmd| cmd.seq() != cmd_seq);
        return false;
    }
    true
}

/// Drains all pending [`WinCommand`]s on the worker thread.
///
/// On a successful `RegisterHotKey`, inserts `entry` into
/// `shared.registered` immediately on the worker thread *before* sending
/// the reply so:
/// 1. An immediately arriving `WM_HOTKEY` can never race ahead of insertion.
/// 2. A caller `recv_timeout` can never leak an untracked `atom_id` across
///    `stop()`.
pub(super) fn drain_commands(
    shared: &Mutex<WindowsSharedState>,
    mut register_fn: impl FnMut(i32, WindowsKeySpec) -> Result<(), u32>,
    mut unregister_fn: impl FnMut(i32),
) {
    loop {
        let cmd = {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.commands.pop_front()
        };
        let Some(cmd) = cmd else {
            break;
        };
        match cmd {
            WinCommand::Register {
                cmd_seq: _,
                atom_id,
                spec,
                entry,
                reply,
            } => {
                let result = match register_fn(atom_id, spec) {
                    Ok(()) => {
                        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                        guard
                            .registered
                            .insert(entry.id.clone(), (atom_id, spec, entry));
                        Ok(())
                    }
                    Err(err_code) => {
                        if err_code == ERROR_HOTKEY_ALREADY_REGISTERED {
                            Err(HotkeyError::Conflict {
                                id: entry.id,
                                shortcut: entry.effective,
                                conflicting_id: None,
                                detail: "ERROR_HOTKEY_ALREADY_REGISTERED (1409)".to_owned(),
                            })
                        } else {
                            Err(HotkeyError::BackendFailure {
                                backend: BackendKind::Windows,
                                detail: format!(
                                    "Win32 RegisterHotKey failed with error {err_code}"
                                ),
                            })
                        }
                    }
                };
                let _ = reply.send(result);
            }
            WinCommand::Unregister {
                cmd_seq: _,
                atom_id,
                reply,
            } => {
                unregister_fn(atom_id);
                let _ = reply.send(());
            }
        }
    }
}

pub(super) fn dispatch_wm_hotkey(
    shared: &Mutex<WindowsSharedState>,
    atom_id: i32,
    timestamp_ms: Option<u64>,
) -> bool {
    let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
    for (id_atom, _, registered) in guard.registered.values() {
        if *id_atom == atom_id {
            return guard.sink.emit(HotkeyEvent::Triggered {
                id: registered.id.clone(),
                action: registered.action.clone(),
                shortcut: registered.effective,
                backend: BackendKind::Windows,
                timestamp_ms,
            });
        }
    }
    false
}

pub(super) fn drain_registered_atoms(shared: &Mutex<WindowsSharedState>) -> Vec<i32> {
    let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
    let list = guard.registered.values().map(|(a, _, _)| *a).collect();
    guard.registered.clear();
    list
}
