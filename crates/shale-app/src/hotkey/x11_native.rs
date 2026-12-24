//! Native Linux `x11rb` connection, key-grab management, and blocking event loop.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use x11rb::connection::Connection as _;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{
    CLIENT_MESSAGE_EVENT, ClientMessageData, ClientMessageEvent, ConnectionExt as _,
    CreateWindowAux, EventMask, GrabMode, Mapping, ModMask, Window, WindowClass,
};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;

use super::status::{conflict_fallback_instructions, generic_fallback_instructions};
use super::x11::{X11KeySpec, X11Keymap};
use super::{
    BackendAvailability, BackendKind, HotkeyError, HotkeyEvent, HotkeyEventSink, Platform,
    RegisteredShortcut, RegistrationFailureReason, ShortcutBinding,
};

struct X11SharedState {
    sink: HotkeyEventSink,
    keymap: X11Keymap,
    /// The keycodes are empty while the keyboard layout has no key for the
    /// shortcut, or while another client holds it on the current layout.
    grabs: BTreeMap<String, (X11KeySpec, Vec<u8>, RegisteredShortcut)>,
}

/// Reads the keyboard and modifier mapping that the X server uses now.
fn read_keymap(conn: &RustConnection) -> Result<X11Keymap, ReplyError> {
    let min_keycode = conn.setup().min_keycode;
    let count = conn
        .setup()
        .max_keycode
        .saturating_sub(min_keycode)
        .saturating_add(1);
    let keyboard = conn.get_keyboard_mapping(min_keycode, count)?;
    let modifiers = conn.get_modifier_mapping()?;
    let keyboard = keyboard.reply()?;
    Ok(X11Keymap {
        min_keycode,
        keysyms_per_keycode: keyboard.keysyms_per_keycode,
        keysyms: keyboard.keysyms,
        modifier_keycodes: modifiers.reply()?.keycodes,
    })
}

/// Grabs `spec` on all `keycodes`, or on none of them if one fails.
fn grab_keycodes(
    conn: &RustConnection,
    root: Window,
    spec: &X11KeySpec,
    keycodes: &[u8],
) -> Result<(), ReplyError> {
    for &keycode in keycodes {
        for &modifiers in &spec.ignore_lock_masks {
            let grabbed = conn
                .grab_key(
                    false,
                    root,
                    ModMask::from(modifiers),
                    keycode,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )
                .map_err(ReplyError::from)
                .and_then(|cookie| cookie.check());
            if let Err(err) = grabbed {
                // Releasing a key that was not grabbed yet has no effect.
                ungrab_keycodes(conn, root, spec, keycodes);
                return Err(err);
            }
        }
    }
    let _ = conn.flush();
    Ok(())
}

fn ungrab_keycodes(conn: &RustConnection, root: Window, spec: &X11KeySpec, keycodes: &[u8]) {
    for &keycode in keycodes {
        for &modifiers in &spec.ignore_lock_masks {
            let _ = conn.ungrab_key(keycode, root, ModMask::from(modifiers));
        }
    }
    let _ = conn.flush();
}

fn is_already_grabbed(err: &ReplyError) -> bool {
    matches!(err, ReplyError::X11Error(x11_err) if x11_err.error_kind == ErrorKind::Access)
}

/// Moves every grab to the keycodes that the current layout has for it.
///
/// The X server grabs physical keys, so after a layout change the old grabs
/// would fire on whatever character their keys type now.
fn regrab_after_mapping_change(conn: &RustConnection, root: Window, shared: &mut X11SharedState) {
    let keymap = match read_keymap(conn) {
        Ok(keymap) => keymap,
        Err(err) => {
            tracing::warn!(error = %err, "failed to read the changed X11 keyboard mapping");
            return;
        }
    };
    // One layout change sends several notifications.
    if keymap == shared.keymap {
        return;
    }
    shared.keymap = keymap;
    let num_lock_mask = shared.keymap.num_lock_mask();
    for (spec, keycodes, registered) in shared.grabs.values_mut() {
        ungrab_keycodes(conn, root, spec, keycodes);
        *spec = spec.with_num_lock_mask(num_lock_mask);
        *keycodes = shared.keymap.keycodes_for_keysym(spec.keysym);
        let failure = if keycodes.is_empty() {
            Some(RegistrationFailureReason::BackendError {
                detail: "the new keyboard layout has no key for it".to_owned(),
            })
        } else {
            grab_keycodes(conn, root, spec, keycodes).err().map(|err| {
                keycodes.clear();
                if is_already_grabbed(&err) {
                    RegistrationFailureReason::Conflict {
                        existing_id: None,
                        detail: "another application holds it on the new keyboard layout"
                            .to_owned(),
                    }
                } else {
                    RegistrationFailureReason::BackendError {
                        detail: format!("XGrabKey failed after a keyboard layout change: {err}"),
                    }
                }
            })
        };
        if let Some(reason) = failure {
            shared.sink.emit(HotkeyEvent::RegistrationFailed {
                id: registered.id.clone(),
                shortcut: registered.effective,
                reason,
                fallback_instructions: conflict_fallback_instructions(
                    Platform::Linux,
                    registered.effective,
                ),
            });
        }
    }
}

pub(super) struct X11NativeState {
    conn: Arc<RustConnection>,
    root: Window,
    wakeup_window: Window,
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

        let keymap = read_keymap(&conn).map_err(|err| HotkeyError::BackendFailure {
            backend: BackendKind::X11,
            detail: format!("failed to read X11 keyboard mapping: {err}"),
        })?;

        let shared = Arc::new(Mutex::new(X11SharedState {
            sink,
            keymap,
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
                        // Sent to every client. Shale has no use for pointer buttons.
                        Ok(Event::MappingNotify(ev)) if ev.request != Mapping::POINTER => {
                            let mut guard = thread_shared.lock().unwrap_or_else(|e| e.into_inner());
                            regrab_after_mapping_change(&thread_conn, root, &mut guard);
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
            shared,
            stop_flag,
            listener_thread: Some(listener_thread),
        })
    }

    pub(super) fn dispatch_keypress(&self, spec: X11KeySpec, timestamp_ms: u64) -> bool {
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let normalized_mask =
            spec.modifier_mask & !(X11KeySpec::LOCK_MASK | shared.keymap.num_lock_mask());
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
        // Held until the grab is stored, so that a layout change in between
        // cannot leave it on the old keycodes.
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let spec =
            X11KeySpec::from_shortcut(effective).with_num_lock_mask(shared.keymap.num_lock_mask());
        if let Some((existing_id, _)) = shared
            .grabs
            .iter()
            .find(|(_, (s, _, _))| s.keysym == spec.keysym && s.modifier_mask == spec.modifier_mask)
        {
            return Err(HotkeyError::Conflict {
                id: binding.id.clone(),
                shortcut: effective,
                conflicting_id: Some(existing_id.clone()),
                detail: "XGrabKey BadAccess: key combination already grabbed".to_owned(),
            });
        }

        let keycodes = shared.keymap.keycodes_for_keysym(spec.keysym);
        if keycodes.is_empty() {
            return Err(HotkeyError::BackendFailure {
                backend: BackendKind::X11,
                detail: format!(
                    "X11 keymap has no keycode mapped to keysym 0x{:04x}",
                    spec.keysym
                ),
            });
        }

        grab_keycodes(&self.conn, self.root, &spec, &keycodes).map_err(|err| {
            if is_already_grabbed(&err) {
                HotkeyError::Conflict {
                    id: binding.id.clone(),
                    shortcut: effective,
                    conflicting_id: None,
                    detail:
                        "XGrabKey BadAccess: key combination already grabbed by another X11 client"
                            .to_owned(),
                }
            } else {
                HotkeyError::BackendFailure {
                    backend: BackendKind::X11,
                    detail: format!("XGrabKey failed: {err}"),
                }
            }
        })?;

        let registered = RegisteredShortcut {
            id: binding.id.clone(),
            action: binding.action.clone(),
            requested: binding.shortcut,
            effective,
            description: binding.description.clone(),
            backend: BackendKind::X11,
            portal_trigger_description: None,
        };
        shared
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
            ungrab_keycodes(&self.conn, self.root, &spec, &keycodes);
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
            ungrab_keycodes(&self.conn, self.root, &spec, &keycodes);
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
