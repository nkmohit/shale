//! Native Linux `x11rb` connection, key-grab management, and blocking event loop.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use x11rb::connection::Connection as _;
use x11rb::errors::ReplyError;
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    CLIENT_MESSAGE_EVENT, ClientMessageData, ClientMessageEvent, ConnectionExt as _,
    CreateWindowAux, EventMask, GrabMode, Mapping, ModMask, Window, WindowClass,
};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;

use super::status::{
    active_binding_status, failure_details_from_error, generic_fallback_instructions,
    lost_binding_status,
};
use super::x11::{X11KeySpec, X11Keymap};
use super::{
    BackendAvailability, BackendKind, GlobalShortcut, HotkeyError, HotkeyEvent, HotkeyEventSink,
    Platform, RegisteredShortcut, ShortcutBinding,
};

struct X11SharedState {
    sink: HotkeyEventSink,
    keymap: X11Keymap,
    grabs: BTreeMap<String, X11Grab>,
}

struct X11Grab {
    spec: X11KeySpec,
    /// Empty while the shortcut is not grabbed, see `problem`.
    keycodes: Vec<u8>,
    registered: RegisteredShortcut,
    /// Why the last keyboard layout change left the shortcut without a grab.
    problem: Option<HotkeyError>,
}

/// Asks the X server to report every change of the keyboard map.
///
/// A client that uses the XKB extension no longer gets the core `MappingNotify`
/// for a new keymap, such as one from `setxkbmap`, so it must ask for the XKB
/// events. They, like `MappingNotify`, do not depend on the focused window.
fn select_keymap_events(conn: &RustConnection) -> Result<(), ReplyError> {
    let version = conn.xkb_use_extension(1, 0)?.reply()?;
    if !version.supported {
        return Err(ReplyError::ConnectionError(
            x11rb::errors::ConnectionError::UnsupportedExtension,
        ));
    }
    let map_parts = xkb::MapPart::KEY_TYPES | xkb::MapPart::KEY_SYMS | xkb::MapPart::MODIFIER_MAP;
    conn.xkb_select_events(
        xkb::ID::USE_CORE_KBD.into(),
        xkb::EventType::default(),
        xkb::EventType::NEW_KEYBOARD_NOTIFY | xkb::EventType::MAP_NOTIFY,
        map_parts,
        map_parts,
        &xkb::SelectEventsAux::new(),
    )?
    .check()
}

/// Reads the keyboard and modifier mapping that the X server uses now.
///
/// The core `GetKeyboardMapping` mixes the layouts and modifier levels of a key
/// in one list, so the symbols come from the XKB extension.
fn read_keymap(conn: &RustConnection) -> Result<X11Keymap, ReplyError> {
    let none = xkb::MapPart::default();
    let map = conn.xkb_get_map(
        xkb::ID::USE_CORE_KBD.into(),
        xkb::MapPart::KEY_SYMS,
        none,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        xkb::VMod::default(),
        0,
        0,
        0,
        0,
        0,
        0,
    )?;
    let modifiers = conn.get_modifier_mapping()?;
    let map = map.reply()?;
    let keys = map
        .map
        .syms_rtrn
        .unwrap_or_default()
        .iter()
        .map(|key| {
            // The low four bits hold the number of groups.
            let groups = usize::from(key.group_info & 0x0f);
            key.syms
                .chunks(usize::from(key.width).max(1))
                .take(groups)
                .map(<[u32]>::to_vec)
                .collect()
        })
        .collect();
    Ok(X11Keymap {
        min_keycode: map.first_key_sym,
        keys,
        modifier_keycodes: modifiers.reply()?.keycodes,
    })
}

/// Returns which of the loaded keyboard layouts is in use now.
fn active_group(conn: &RustConnection) -> Result<u8, ReplyError> {
    let state = conn.xkb_get_state(xkb::ID::USE_CORE_KBD.into())?.reply()?;
    Ok(state.group.into())
}

fn keymap_error(err: &ReplyError) -> HotkeyError {
    HotkeyError::BackendFailure {
        backend: BackendKind::X11,
        detail: format!("failed to read X11 keyboard mapping: {err}"),
    }
}

/// Finds the keys for `shortcut` on the current layout and grabs them.
fn grab_shortcut(
    conn: &RustConnection,
    root: Window,
    keymap: &X11Keymap,
    id: &str,
    shortcut: GlobalShortcut,
) -> Result<(X11KeySpec, Vec<u8>), HotkeyError> {
    let spec = X11KeySpec::from_shortcut(shortcut).with_num_lock_mask(keymap.num_lock_mask());
    let group = active_group(conn).map_err(|err| keymap_error(&err))?;
    let keycodes = keymap
        .resolve_keycodes(spec.keysym, shortcut.key.canonical_name(), group)
        .map_err(|reason| HotkeyError::UnsafeGlobalShortcut { shortcut, reason })?;
    grab_keycodes(conn, root, &spec, &keycodes).map_err(|err| {
        if is_already_grabbed(&err) {
            HotkeyError::Conflict {
                id: id.to_owned(),
                shortcut,
                conflicting_id: None,
                detail: "XGrabKey BadAccess: key combination already grabbed by another X11 client"
                    .to_owned(),
            }
        } else {
            HotkeyError::BackendFailure {
                backend: BackendKind::X11,
                detail: format!("XGrabKey failed: {err}"),
            }
        }
    })?;
    Ok((spec, keycodes))
}

impl X11Grab {
    /// Releases the old keys and grabs those that the current layout has.
    fn move_to(
        &mut self,
        conn: &RustConnection,
        root: Window,
        keymap: &X11Keymap,
    ) -> Result<(), HotkeyError> {
        ungrab_keycodes(conn, root, &self.spec, &self.keycodes);
        self.keycodes.clear();
        let RegisteredShortcut { id, effective, .. } = &self.registered;
        let grabbed = grab_shortcut(conn, root, keymap, id, *effective);
        self.problem = grabbed.as_ref().err().cloned();
        (self.spec, self.keycodes) = grabbed?;
        Ok(())
    }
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
/// would fire on whatever character their keys type now. A switch between
/// layouts that are both loaded is not a change: the shortcut stays on its key.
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
    for grab in shared.grabs.values_mut() {
        let was_lost = grab.problem.is_some();
        let moved = grab.move_to(conn, root, &shared.keymap);
        let registered = &grab.registered;
        let status = match moved {
            Ok(()) if !was_lost => continue,
            Ok(()) => active_binding_status(registered, Platform::Linux),
            Err(err) => {
                let (reason, fallback_instructions) =
                    failure_details_from_error(&err, Platform::Linux, registered.effective);
                shared.sink.emit(HotkeyEvent::RegistrationFailed {
                    id: registered.id.clone(),
                    shortcut: registered.effective,
                    reason,
                    fallback_instructions,
                });
                lost_binding_status(registered, Platform::Linux, lost_grab_problem(&err))
            }
        };
        shared.sink.emit(HotkeyEvent::StatusChanged(status));
    }
}

fn lost_grab_problem(err: &HotkeyError) -> String {
    format!("The shortcut stopped working when the keyboard layout changed: {err}")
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

        // Before the first read, so that no change in between is missed.
        select_keymap_events(&conn).map_err(|err| keymap_error(&err))?;
        let keymap = read_keymap(&conn).map_err(|err| keymap_error(&err))?;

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
                            for grab in guard.grabs.values() {
                                let registered = &grab.registered;
                                if grab.spec.modifier_mask == normalized_mask
                                    && grab.keycodes.contains(&ev.detail)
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
                        Ok(Event::XkbNewKeyboardNotify(_) | Event::XkbMapNotify(_)) => {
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
        for grab in shared.grabs.values() {
            let registered = &grab.registered;
            if grab.spec.keysym == spec.keysym && grab.spec.modifier_mask == normalized_mask {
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
        let spec = X11KeySpec::from_shortcut(effective);
        if let Some((existing_id, _)) = shared.grabs.iter().find(|(_, grab)| {
            grab.spec.keysym == spec.keysym && grab.spec.modifier_mask == spec.modifier_mask
        }) {
            return Err(HotkeyError::Conflict {
                id: binding.id.clone(),
                shortcut: effective,
                conflicting_id: Some(existing_id.clone()),
                detail: "XGrabKey BadAccess: key combination already grabbed".to_owned(),
            });
        }

        let (spec, keycodes) = grab_shortcut(
            &self.conn,
            self.root,
            &shared.keymap,
            &binding.id,
            effective,
        )?;

        let registered = RegisteredShortcut {
            id: binding.id.clone(),
            action: binding.action.clone(),
            requested: binding.shortcut,
            effective,
            description: binding.description.clone(),
            backend: BackendKind::X11,
            portal_trigger_description: None,
        };
        shared.grabs.insert(
            binding.id.clone(),
            X11Grab {
                spec,
                keycodes,
                registered: registered.clone(),
                problem: None,
            },
        );
        Ok(registered)
    }

    /// Why the shortcut registered under `id` has no grab now.
    pub(super) fn binding_problem(&self, id: &str) -> Option<String> {
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared
            .grabs
            .get(id)?
            .problem
            .as_ref()
            .map(lost_grab_problem)
    }

    /// Tries again to grab a shortcut that a layout change left without a grab.
    /// If that fails, the next layout change still tries once more.
    pub(super) fn restore_binding(&self, id: &str) -> Result<RegisteredShortcut, HotkeyError> {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let X11SharedState { keymap, grabs, .. } = &mut *shared;
        let grab = grabs
            .get_mut(id)
            .ok_or_else(|| HotkeyError::NotRegistered { id: id.to_owned() })?;
        *keymap = read_keymap(&self.conn).map_err(|err| keymap_error(&err))?;
        grab.move_to(&self.conn, self.root, keymap)?;
        Ok(grab.registered.clone())
    }

    pub(super) fn unregister(&self, id: &str) {
        let removed = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .grabs
            .remove(id);
        if let Some(grab) = removed {
            ungrab_keycodes(&self.conn, self.root, &grab.spec, &grab.keycodes);
        }
    }

    pub(super) fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .grabs
            .values()
            .filter(|grab| grab.problem.is_none())
            .map(|grab| grab.registered.clone())
            .collect()
    }

    pub(super) fn stop(&mut self) {
        let grabs = {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut shared.grabs)
        };
        for grab in grabs.values() {
            ungrab_keycodes(&self.conn, self.root, &grab.spec, &grab.keycodes);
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
