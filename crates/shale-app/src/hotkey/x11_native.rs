//! Native Linux `x11rb` connection, key-grab management, and blocking event loop.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use x11rb::connection::Connection as _;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{
    CLIENT_MESSAGE_EVENT, ClientMessageData, ClientMessageEvent, ConnectionExt as _,
    CreateWindowAux, EventMask, GrabMode, ModMask, Window, WindowClass,
};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;

use super::status::generic_fallback_instructions;
use super::x11::X11KeySpec;
use super::{
    BackendAvailability, BackendKind, HotkeyError, HotkeyEvent, HotkeyEventSink, Platform,
    RegisteredShortcut, ShortcutBinding,
};

struct X11SharedState {
    sink: HotkeyEventSink,
    grabs: BTreeMap<String, (X11KeySpec, Vec<u8>, RegisteredShortcut)>,
}

pub(super) struct X11NativeState {
    conn: Arc<RustConnection>,
    root: Window,
    wakeup_window: Window,
    min_keycode: u8,
    keysyms_per_keycode: usize,
    keysyms: Vec<u32>,
    shared: Arc<Mutex<X11SharedState>>,
    stop_flag: Arc<AtomicBool>,
    listener_thread: Option<std::thread::JoinHandle<()>>,
}

pub(super) fn probe_x11_display(display: Option<&str>) -> BackendAvailability {
    match RustConnection::connect(display) {
        Ok(_) => BackendAvailability::Available,
        Err(err) => BackendAvailability::Unavailable {
            reason: format!("unable to connect to X11 display: {err}"),
            fallback_instructions:
                "Bind `shale --quick-ask` in your X11 window manager (e.g. sxhkd, i3, or desktop shortcut settings), or use Ctrl+Shift+Space inside Shale.".to_owned(),
        },
    }
}

impl X11NativeState {
    pub(super) fn start(display: &str, sink: HotkeyEventSink) -> Result<Self, HotkeyError> {
        let (conn, screen_num) = RustConnection::connect(Some(display)).map_err(|err| {
            HotkeyError::PortalUnavailable {
                backend: BackendKind::X11,
                reason: format!("failed to connect to X11 display '{display}': {err}"),
                fallback_instructions: generic_fallback_instructions(
                    Platform::Linux,
                    BackendKind::X11,
                ),
            }
        })?;
        let conn = Arc::new(conn);

        let root = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| HotkeyError::BackendFailure {
                backend: BackendKind::X11,
                detail: format!("X11 screen {screen_num} not found"),
            })?
            .root;

        let wakeup_window = conn
            .generate_id()
            .map_err(|err| HotkeyError::BackendFailure {
                backend: BackendKind::X11,
                detail: format!("failed to allocate X11 wakeup window ID: {err}"),
            })?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            wakeup_window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .map_err(ReplyError::from)
        .and_then(|cookie| cookie.check())
        .map_err(|err| HotkeyError::BackendFailure {
            backend: BackendKind::X11,
            detail: format!("failed to create X11 wakeup window: {err}"),
        })?;

        let min_keycode = conn.setup().min_keycode;
        let max_keycode = conn.setup().max_keycode;
        let count = max_keycode.saturating_sub(min_keycode).saturating_add(1);
        let mapping = conn
            .get_keyboard_mapping(min_keycode, count)
            .map_err(|err| HotkeyError::BackendFailure {
                backend: BackendKind::X11,
                detail: format!("failed to request X11 keyboard mapping: {err}"),
            })?
            .reply()
            .map_err(|err| HotkeyError::BackendFailure {
                backend: BackendKind::X11,
                detail: format!("failed to read X11 keyboard mapping: {err}"),
            })?;

        let shared = Arc::new(Mutex::new(X11SharedState {
            sink,
            grabs: BTreeMap::new(),
        }));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let thread_conn = Arc::clone(&conn);
        let thread_shared = Arc::clone(&shared);
        let thread_stop = Arc::clone(&stop_flag);
        let listener_thread = std::thread::Builder::new()
            .name("shale-x11-hotkey".to_owned())
            .spawn(move || {
                const RELEVANT_MODS: u16 = X11KeySpec::CONTROL_MASK
                    | X11KeySpec::SHIFT_MASK
                    | X11KeySpec::MOD1_MASK
                    | X11KeySpec::MOD4_MASK;
                while !thread_stop.load(Ordering::Acquire) {
                    match thread_conn.wait_for_event() {
                        Ok(Event::KeyPress(ev)) => {
                            let normalized_mask = u16::from(ev.state) & RELEVANT_MODS;
                            let guard = thread_shared.lock().unwrap_or_else(|e| e.into_inner());
                            for (grab_spec, keycodes, registered) in guard.grabs.values() {
                                if grab_spec.modifier_mask == normalized_mask
                                    && keycodes.contains(&ev.detail)
                                {
                                    guard.sink.emit(HotkeyEvent::Triggered {
                                        id: registered.id.clone(),
                                        action: registered.action.clone(),
                                        shortcut: registered.effective,
                                        backend: BackendKind::X11,
                                        timestamp_ms: Some(u64::from(ev.time)),
                                    });
                                    break;
                                }
                            }
                        }
                        Ok(Event::ClientMessage(ev)) if ev.window == wakeup_window => {
                            if thread_stop.load(Ordering::Acquire) {
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            if !thread_stop.load(Ordering::Acquire) {
                                tracing::warn!(
                                    error = %err,
                                    "X11 global hotkey event loop disconnected"
                                );
                            }
                            break;
                        }
                    }
                }
            })
            .map_err(|err| HotkeyError::BackendFailure {
                backend: BackendKind::X11,
                detail: format!("failed to spawn X11 hotkey listener thread: {err}"),
            })?;

        Ok(Self {
            conn,
            root,
            wakeup_window,
            min_keycode,
            keysyms_per_keycode: usize::from(mapping.keysyms_per_keycode),
            keysyms: mapping.keysyms,
            shared,
            stop_flag,
            listener_thread: Some(listener_thread),
        })
    }

    fn keycodes_for_keysym(&self, target_keysym: u32) -> Vec<u8> {
        if self.keysyms_per_keycode == 0 {
            return Vec::new();
        }
        let mut matches = Vec::new();
        for (offset, chunk) in self.keysyms.chunks(self.keysyms_per_keycode).enumerate() {
            if chunk.contains(&target_keysym)
                && let Ok(offset_u8) = u8::try_from(offset)
                && let Some(keycode) = self.min_keycode.checked_add(offset_u8)
            {
                matches.push(keycode);
            }
        }
        matches
    }

    pub(super) fn dispatch_keypress(&self, spec: X11KeySpec, timestamp_ms: u64) -> bool {
        let normalized_mask = spec.modifier_mask & !(X11KeySpec::LOCK_MASK | X11KeySpec::MOD2_MASK);
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        for (grab_spec, _, registered) in shared.grabs.values() {
            if grab_spec.keysym == spec.keysym && grab_spec.modifier_mask == normalized_mask {
                return shared.sink.emit(HotkeyEvent::Triggered {
                    id: registered.id.clone(),
                    action: registered.action.clone(),
                    shortcut: registered.effective,
                    backend: BackendKind::X11,
                    timestamp_ms: Some(timestamp_ms),
                });
            }
        }
        false
    }

    pub(super) fn register(
        &self,
        binding: &ShortcutBinding,
    ) -> Result<RegisteredShortcut, HotkeyError> {
        let effective = binding.shortcut.normalize_for_platform(Platform::Linux);
        let spec = X11KeySpec::from_shortcut(effective);
        {
            let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((existing_id, _)) = shared.grabs.iter().find(|(_, (s, _, _))| {
                s.keysym == spec.keysym && s.modifier_mask == spec.modifier_mask
            }) {
                return Err(HotkeyError::Conflict {
                    id: binding.id.clone(),
                    shortcut: effective,
                    conflicting_id: Some(existing_id.clone()),
                    detail: "XGrabKey BadAccess: key combination already grabbed".to_owned(),
                });
            }
        }

        let keycodes = self.keycodes_for_keysym(spec.keysym);
        if keycodes.is_empty() {
            return Err(HotkeyError::BackendFailure {
                backend: BackendKind::X11,
                detail: format!(
                    "X11 keymap has no keycode mapped to keysym 0x{:04x}",
                    spec.keysym
                ),
            });
        }

        let mut applied: Vec<(u8, u16)> = Vec::new();
        for &keycode in &keycodes {
            for &lock_mask in &spec.ignore_lock_masks {
                let mod_bits = spec.modifier_mask | lock_mask;
                let grab_res = self
                    .conn
                    .grab_key(
                        false,
                        self.root,
                        ModMask::from(mod_bits),
                        keycode,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )
                    .map_err(ReplyError::from)
                    .and_then(|cookie| cookie.check());

                match grab_res {
                    Ok(()) => applied.push((keycode, mod_bits)),
                    Err(err) => {
                        for (kc, mb) in applied {
                            let _ = self.conn.ungrab_key(kc, self.root, ModMask::from(mb));
                        }
                        let _ = self.conn.flush();
                        if matches!(
                            &err,
                            ReplyError::X11Error(x11_err)
                                if x11_err.error_kind == ErrorKind::Access
                        ) {
                            return Err(HotkeyError::Conflict {
                                id: binding.id.clone(),
                                shortcut: effective,
                                conflicting_id: None,
                                detail:
                                    "XGrabKey BadAccess: key combination already grabbed by another X11 client"
                                        .to_owned(),
                            });
                        }
                        return Err(HotkeyError::BackendFailure {
                            backend: BackendKind::X11,
                            detail: format!("XGrabKey failed: {err}"),
                        });
                    }
                }
            }
        }
        let _ = self.conn.flush();

        let registered = RegisteredShortcut {
            id: binding.id.clone(),
            action: binding.action.clone(),
            requested: binding.shortcut,
            effective,
            description: binding.description.clone(),
            backend: BackendKind::X11,
            portal_trigger_description: None,
        };
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .grabs
            .insert(binding.id.clone(), (spec, keycodes, registered.clone()));
        Ok(registered)
    }

    pub(super) fn unregister(&self, id: &str) {
        let removed = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .grabs
            .remove(id);
        if let Some((spec, keycodes, _)) = removed {
            for keycode in keycodes {
                for &lock_mask in &spec.ignore_lock_masks {
                    let _ = self.conn.ungrab_key(
                        keycode,
                        self.root,
                        ModMask::from(spec.modifier_mask | lock_mask),
                    );
                }
            }
            let _ = self.conn.flush();
        }
    }

    pub(super) fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .grabs
            .values()
            .map(|(_, _, r)| r.clone())
            .collect()
    }

    pub(super) fn stop(&mut self) {
        let grabs: Vec<(X11KeySpec, Vec<u8>)> = {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let items = shared
                .grabs
                .values()
                .map(|(spec, keycodes, _)| (*spec, keycodes.clone()))
                .collect();
            shared.grabs.clear();
            items
        };
        for (spec, keycodes) in grabs {
            for keycode in keycodes {
                for &lock_mask in &spec.ignore_lock_masks {
                    let _ = self.conn.ungrab_key(
                        keycode,
                        self.root,
                        ModMask::from(spec.modifier_mask | lock_mask),
                    );
                }
            }
        }
        self.stop_flag.store(true, Ordering::Release);
        let wake_event = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: self.wakeup_window,
            type_: 0,
            data: ClientMessageData::from([0u32; 5]),
        };
        let _ = self
            .conn
            .send_event(false, self.wakeup_window, EventMask::NO_EVENT, wake_event);
        let _ = self.conn.destroy_window(self.wakeup_window);
        let _ = self.conn.flush();
        if let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }
    }
}
