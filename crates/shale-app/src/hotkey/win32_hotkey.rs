//! Native Windows Win32 `RegisterHotKey` FFI bindings and dedicated message-loop worker.

use std::ffi::c_void;
use std::sync::{Arc, Mutex, mpsc as std_mpsc};

use super::win_queue::{
    WinCommand, WindowsSharedState, dispatch_wm_hotkey as queue_dispatch_wm_hotkey, drain_commands,
    drain_registered_atoms, enqueue_and_post,
};
use super::windows::{WindowsKeySpec, resolve_vk_on_layout};
use super::{
    BackendKind, HotkeyError, HotkeyEventSink, Platform, RegisteredShortcut, ShortcutBinding,
};

const WM_QUIT: u32 = 0x0012;
const WM_HOTKEY: u32 = 0x0312;
const WM_APP_HOTKEY_CMD: u32 = 0x8001;
const PM_NOREMOVE: u32 = 0x0000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Msg {
    pub hwnd: *mut c_void,
    pub message: u32,
    pub w_param: usize,
    pub l_param: isize,
    pub time: u32,
    pub pt: Point,
}

impl Default for Msg {
    fn default() -> Self {
        Self {
            hwnd: std::ptr::null_mut(),
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            pt: Point::default(),
        }
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterHotKey(h_wnd: *mut c_void, id: i32, fs_modifiers: u32, vk: u32) -> i32;
    fn UnregisterHotKey(h_wnd: *mut c_void, id: i32) -> i32;
    fn PeekMessageW(
        lp_msg: *mut Msg,
        h_wnd: *mut c_void,
        w_msg_filter_min: u32,
        w_msg_filter_max: u32,
        w_remove_msg: u32,
    ) -> i32;
    fn GetMessageW(
        lp_msg: *mut Msg,
        h_wnd: *mut c_void,
        w_msg_filter_min: u32,
        w_msg_filter_max: u32,
    ) -> i32;
    fn PostThreadMessageW(id_thread: u32, msg: u32, w_param: usize, l_param: isize) -> i32;
    fn GetForegroundWindow() -> *mut c_void;
    fn GetWindowThreadProcessId(h_wnd: *mut c_void, process_id: *mut u32) -> u32;
    fn GetKeyboardLayout(id_thread: u32) -> *mut c_void;
    fn VkKeyScanExW(ch: u16, layout: *mut c_void) -> i16;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn GetLastError() -> u32;
}

/// Returns the keyboard layout the user is typing with.
///
/// Layouts belong to threads, and the hotkey threads never receive input. The
/// thread of the focused window has the layout that the user selected.
fn active_keyboard_layout() -> *mut c_void {
    // SAFETY: these calls take no pointers that they keep. A null window gives
    // thread 0, for which `GetKeyboardLayout` uses the calling thread.
    unsafe {
        let focused_thread = GetWindowThreadProcessId(GetForegroundWindow(), std::ptr::null_mut());
        let layout = GetKeyboardLayout(focused_thread);
        if layout.is_null() {
            GetKeyboardLayout(0)
        } else {
            layout
        }
    }
}

pub(super) struct WindowsNativeState {
    thread_id: u32,
    shared: Arc<Mutex<WindowsSharedState>>,
    worker_thread: Option<std::thread::JoinHandle<()>>,
}

impl WindowsNativeState {
    pub(super) fn start(sink: HotkeyEventSink) -> Result<Self, HotkeyError> {
        let shared = Arc::new(Mutex::new(WindowsSharedState::new(sink)));
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<u32>(1);
        let worker_shared = Arc::clone(&shared);
        let worker_thread = std::thread::Builder::new()
            .name("shale-win-hotkey".to_owned())
            .spawn(move || run_message_loop(worker_shared, ready_tx))
            .map_err(|err| HotkeyError::BackendFailure {
                backend: BackendKind::Windows,
                detail: format!("failed to spawn Windows hotkey message thread: {err}"),
            })?;

        let thread_id = ready_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|err| HotkeyError::BackendFailure {
                backend: BackendKind::Windows,
                detail: format!("Windows hotkey message thread failed to initialize: {err}"),
            })?;

        Ok(Self {
            thread_id,
            shared,
            worker_thread: Some(worker_thread),
        })
    }

    pub(super) fn dispatch_wm_hotkey(&self, hotkey_atom_id: i32) -> bool {
        queue_dispatch_wm_hotkey(&self.shared, hotkey_atom_id, None)
    }

    pub(super) fn atom_id_for(&self, id: &str) -> Option<i32> {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.registered.get(id).map(|(atom, _, _)| *atom)
    }

    pub(super) fn register(
        &self,
        next_atom_id: &mut i32,
        binding: &ShortcutBinding,
    ) -> Result<RegisteredShortcut, HotkeyError> {
        let effective = binding.shortcut.normalize_for_platform(Platform::Windows);
        let mut spec = WindowsKeySpec::from_shortcut(effective);
        // The binding follows the layout that is active now. Windows sends layout
        // changes only to focused windows, which this backend does not have.
        let layout = active_keyboard_layout();
        spec.vk_code = resolve_vk_on_layout(effective.key, |character| {
            // SAFETY: `layout` came from `GetKeyboardLayout`.
            unsafe { VkKeyScanExW(character, layout) }
        })
        .map_err(|reason| HotkeyError::UnsafeGlobalShortcut {
            shortcut: effective,
            reason,
        })?;
        {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((existing_id, _)) = guard
                .registered
                .iter()
                .find(|(_, (_, s, _))| s.mod_flags == spec.mod_flags && s.vk_code == spec.vk_code)
            {
                return Err(HotkeyError::Conflict {
                    id: binding.id.clone(),
                    shortcut: effective,
                    conflicting_id: Some(existing_id.clone()),
                    detail: "ERROR_HOTKEY_ALREADY_REGISTERED (1409)".to_owned(),
                });
            }
        }

        let atom_id = *next_atom_id;
        // Win32 RegisterHotKey application IDs must stay within 0x0000..=0xBFFF.
        *next_atom_id = if *next_atom_id >= 0xBFFF {
            1
        } else {
            *next_atom_id + 1
        };

        let entry = RegisteredShortcut {
            id: binding.id.clone(),
            action: binding.action.clone(),
            requested: binding.shortcut,
            effective,
            description: binding.description.clone(),
            backend: BackendKind::Windows,
            portal_trigger_description: None,
        };

        let (reply_tx, reply_rx) = std_mpsc::sync_channel::<Result<(), HotkeyError>>(1);
        let thread_id = self.thread_id;
        let entry_for_worker = entry.clone();
        let posted = enqueue_and_post(
            &self.shared,
            move |cmd_seq| WinCommand::Register {
                cmd_seq,
                atom_id,
                spec,
                entry: entry_for_worker,
                reply: reply_tx,
            },
            // SAFETY: `PostThreadMessageW` takes only integers, so there is no memory
            // for it to misuse. `thread_id` names the worker, which created its message
            // queue before publishing the id. If it has exited, the call returns 0.
            || unsafe { PostThreadMessageW(thread_id, WM_APP_HOTKEY_CMD, 0, 0) != 0 },
        );
        if !posted {
            return Err(HotkeyError::BackendFailure {
                backend: BackendKind::Windows,
                detail: "failed to post RegisterHotKey command to Windows hotkey thread".to_owned(),
            });
        }
        let outcome = reply_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|err| HotkeyError::BackendFailure {
                backend: BackendKind::Windows,
                detail: format!("timed out waiting for Windows RegisterHotKey reply: {err}"),
            })?;
        outcome?;
        Ok(entry)
    }

    pub(super) fn unregister(&self, id: &str) {
        let removed = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .registered
            .remove(id);
        if let Some((atom_id, _, _)) = removed {
            let (reply_tx, reply_rx) = std_mpsc::sync_channel::<()>(1);
            let thread_id = self.thread_id;
            let posted = enqueue_and_post(
                &self.shared,
                move |cmd_seq| WinCommand::Unregister {
                    cmd_seq,
                    atom_id,
                    reply: reply_tx,
                },
                // SAFETY: Same as in `register`: only integers are passed, and
                // `thread_id` names the worker that owns the message queue.
                || unsafe { PostThreadMessageW(thread_id, WM_APP_HOTKEY_CMD, 0, 0) != 0 },
            );
            if posted {
                let _ = reply_rx.recv_timeout(std::time::Duration::from_secs(2));
            }
        }
    }

    pub(super) fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .registered
            .values()
            .map(|(_, _, r)| r.clone())
            .collect()
    }

    pub(super) fn stop(&mut self) {
        // SAFETY: Only integers are passed. The unjoined `worker_thread` handle keeps
        // Windows from reusing `self.thread_id`, so `WM_QUIT` reaches no other thread.
        // If the worker already exited, the call fails and the result is ignored.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
        }
        if let Some(handle) = self.worker_thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_message_loop(shared: Arc<Mutex<WindowsSharedState>>, ready_tx: std_mpsc::SyncSender<u32>) {
    let mut msg = Msg::default();
    // Force creation of this thread's message queue before publishing thread_id.
    // SAFETY: `msg` is a live, writable `Msg`, whose `repr(C)` layout matches the
    // Win32 `MSG` on 64-bit and 32-bit targets. A null window handle selects the
    // queue owned by the calling thread.
    unsafe {
        let _ = PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
    }
    // SAFETY: `GetCurrentThreadId` takes no arguments and cannot fail.
    let thread_id = unsafe { GetCurrentThreadId() };
    let _ = ready_tx.send(thread_id);

    loop {
        // SAFETY: `msg` outlives the call and is only written by it. A null window
        // handle reads the message queue that this thread owns.
        let ret = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }
        match msg.message {
            WM_HOTKEY => {
                let atom_id = msg.w_param as i32;
                let _ = queue_dispatch_wm_hotkey(&shared, atom_id, Some(u64::from(msg.time)));
            }
            WM_APP_HOTKEY_CMD => {
                drain_commands(
                    &shared,
                    |atom_id, spec| {
                        // SAFETY: The call takes no memory from us. A null window handle
                        // ties the hotkey to the calling thread, and `drain_commands`
                        // runs this closure on the worker that reads its `WM_HOTKEY`s.
                        let ok = unsafe {
                            RegisterHotKey(
                                std::ptr::null_mut(),
                                atom_id,
                                spec.mod_flags,
                                spec.vk_code,
                            )
                        };
                        if ok != 0 {
                            Ok(())
                        } else {
                            // SAFETY: `GetLastError` takes no arguments and reads this
                            // thread's error slot, which `RegisterHotKey` has just set.
                            Err(unsafe { GetLastError() })
                        }
                    },
                    // SAFETY: No memory is passed. Hotkeys belong to the thread that
                    // registered them, and this closure runs on that same worker. An
                    // unknown `atom_id` only makes the call return 0.
                    |atom_id| unsafe {
                        let _ = UnregisterHotKey(std::ptr::null_mut(), atom_id);
                    },
                );
            }
            _ => {}
        }
    }

    // Unregister any remaining hotkeys owned by this thread before exit.
    for atom_id in drain_registered_atoms(&shared) {
        // SAFETY: No memory is passed, and this is still the worker thread that
        // registered every `atom_id` with a null window handle.
        unsafe {
            let _ = UnregisterHotKey(std::ptr::null_mut(), atom_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::KeyCode;
    use super::super::windows::keycode_to_windows_vk;
    use super::*;

    #[test]
    fn punctuation_resolves_through_the_active_layout() {
        const US_ENGLISH: usize = 0x0409_0409;
        const HKL_MASK: usize = 0xffff_ffff;
        let layout = active_keyboard_layout();
        for key in [
            KeyCode::Minus,
            KeyCode::Equal,
            KeyCode::BracketLeft,
            KeyCode::BracketRight,
            KeyCode::Backslash,
            KeyCode::Semicolon,
            KeyCode::Quote,
            KeyCode::Comma,
            KeyCode::Period,
            KeyCode::Slash,
            KeyCode::Backquote,
        ] {
            let resolved = resolve_vk_on_layout(key, |character| {
                // SAFETY: `layout` came from `GetKeyboardLayout`.
                unsafe { VkKeyScanExW(character, layout) }
            });
            // Other layouts may lack a key or need Shift for it.
            if layout as usize & HKL_MASK == US_ENGLISH {
                assert_eq!(resolved, Ok(keycode_to_windows_vk(key)), "{key:?}");
            }
        }
    }
}
