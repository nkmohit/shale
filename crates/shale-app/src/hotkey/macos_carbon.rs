//! Native macOS Carbon HIToolbox FFI bindings and [`MacOsNativeState`].

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use super::macos::{
    CARBON_EVENT_NOT_HANDLED_ERR, CARBON_HOT_KEY_SIGNATURE, MacOsKeySpec,
    carbon_registration_error, dispatch_macos_carbon_hotkey,
};
use super::macos_layout::virtual_keycode_on_current_layout;
use super::{
    BackendKind, HotkeyError, HotkeyEventSink, Platform, RegisteredShortcut, ShortcutBinding,
};

pub type OSStatus = i32;
pub type OSType = u32;
pub type EventTargetRef = *mut c_void;
pub type EventHandlerRef = *mut c_void;
pub type EventHandlerCallRef = *mut c_void;
pub type EventRef = *mut c_void;
pub type EventHotKeyRef = *mut c_void;
pub type EventHandlerUPP = extern "C" fn(EventHandlerCallRef, EventRef, *mut c_void) -> OSStatus;

const EVENT_CLASS_KEYBOARD: OSType = u32::from_be_bytes(*b"keyb");
const EVENT_HOT_KEY_PRESSED: u32 = 5;
const EVENT_PARAM_DIRECT_OBJECT: OSType = u32::from_be_bytes(*b"----");
const TYPE_EVENT_HOT_KEY_ID: OSType = u32::from_be_bytes(*b"hkid");
const HOT_KEY_SIGNATURE: OSType = CARBON_HOT_KEY_SIGNATURE;
const EVENT_NOT_HANDLED_ERR: OSStatus = CARBON_EVENT_NOT_HANDLED_ERR;
const EVENT_HOT_KEY_EXISTS_ERR: OSStatus = -9878;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EventTypeSpec {
    pub event_class: OSType,
    pub event_kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EventHotKeyID {
    pub signature: OSType,
    pub id: u32,
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> EventTargetRef;
    fn InstallEventHandler(
        in_target: EventTargetRef,
        in_handler: EventHandlerUPP,
        in_num_types: u32,
        in_list: *const EventTypeSpec,
        in_user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> OSStatus;
    fn RemoveEventHandler(in_handler_ref: EventHandlerRef) -> OSStatus;
    fn RegisterEventHotKey(
        in_hot_key_code: u32,
        in_hot_key_modifiers: u32,
        in_hot_key_id: EventHotKeyID,
        in_target: EventTargetRef,
        in_options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> OSStatus;
    fn UnregisterEventHotKey(in_hot_key: EventHotKeyRef) -> OSStatus;
    fn GetEventParameter(
        in_event: EventRef,
        in_name: OSType,
        in_desired_type: OSType,
        out_actual_type: *mut OSType,
        in_buffer_size: usize,
        out_actual_size: *mut usize,
        out_data: *mut c_void,
    ) -> OSStatus;
}

/// Wrapper for opaque Carbon handles only accessed on the main thread
/// under `&mut MacOsBackend`.
#[derive(Clone, Copy)]
struct SendPtr(*mut c_void);

// SAFETY: Carbon handles are only mutated under `&mut MacOsBackend`.
unsafe impl Send for SendPtr {}
// SAFETY: Carbon handles are never dereferenced concurrently from shared refs.
unsafe impl Sync for SendPtr {}

struct MacOsCallbackState {
    sink: HotkeyEventSink,
    by_carbon_id: BTreeMap<u32, RegisteredShortcut>,
}

pub(super) struct MacOsNativeState {
    handler_ref: SendPtr,
    user_data_ptr: SendPtr,
    shared: Arc<Mutex<MacOsCallbackState>>,
    next_carbon_id: u32,
    registered: BTreeMap<String, (u32, SendPtr, MacOsKeySpec, RegisteredShortcut)>,
}

extern "C" fn hotkey_event_handler(
    _call_ref: EventHandlerCallRef,
    event: EventRef,
    user_data: *mut c_void,
) -> OSStatus {
    if user_data.is_null() {
        return EVENT_NOT_HANDLED_ERR;
    }
    let mut hk_id = EventHotKeyID {
        signature: 0,
        id: 0,
    };
    // SAFETY: Carbon passes a valid `event` for the duration of this callback.
    // `hk_id` is a live, writable `repr(C)` `EventHotKeyID`, the type requested by
    // `TYPE_EVENT_HOT_KEY_ID`, and the buffer size is its exact size. Both optional
    // out-pointers may be null.
    let status = unsafe {
        GetEventParameter(
            event,
            EVENT_PARAM_DIRECT_OBJECT,
            TYPE_EVENT_HOT_KEY_ID,
            std::ptr::null_mut(),
            std::mem::size_of::<EventHotKeyID>(),
            std::ptr::null_mut(),
            (&raw mut hk_id).cast::<c_void>(),
        )
    };
    if status != 0 {
        return EVENT_NOT_HANDLED_ERR;
    }
    // SAFETY: `user_data` is kept alive by `MacOsNativeState` until after
    // `RemoveEventHandler` completes synchronously on the main thread in
    // `MacOsBackend::stop()`.
    let shared = unsafe { &*(user_data as *const Mutex<MacOsCallbackState>) };
    let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
    dispatch_macos_carbon_hotkey(hk_id.signature, hk_id.id, &guard.by_carbon_id, &guard.sink)
}

impl MacOsNativeState {
    pub(super) fn start(sink: HotkeyEventSink) -> Result<Self, HotkeyError> {
        let shared = Arc::new(Mutex::new(MacOsCallbackState {
            sink,
            by_carbon_id: BTreeMap::new(),
        }));
        let user_data_raw = Arc::into_raw(Arc::clone(&shared)) as *mut c_void;
        let spec = EventTypeSpec {
            event_class: EVENT_CLASS_KEYBOARD,
            event_kind: EVENT_HOT_KEY_PRESSED,
        };
        let mut handler_ref: EventHandlerRef = std::ptr::null_mut();
        // SAFETY: `spec` and `handler_ref` outlive the call, and Carbon copies the one
        // `EventTypeSpec` it is told to read. `user_data_raw` comes from
        // `Arc::into_raw`, so it holds a strong count that keeps the state alive until
        // `stop()` removes the handler and releases it, or until the error path below.
        let status = unsafe {
            InstallEventHandler(
                GetApplicationEventTarget(),
                hotkey_event_handler,
                1,
                &spec,
                user_data_raw,
                &mut handler_ref,
            )
        };
        if status != 0 || handler_ref.is_null() {
            // SAFETY: `InstallEventHandler` failed so the callback will never fire.
            unsafe {
                drop(Arc::from_raw(
                    user_data_raw as *const Mutex<MacOsCallbackState>,
                ));
            }
            return Err(HotkeyError::BackendFailure {
                backend: BackendKind::MacOs,
                detail: format!("Carbon InstallEventHandler failed with OSStatus {status}"),
            });
        }

        Ok(Self {
            handler_ref: SendPtr(handler_ref),
            user_data_ptr: SendPtr(user_data_raw),
            shared,
            next_carbon_id: 1,
            registered: BTreeMap::new(),
        })
    }

    pub(super) fn register(
        &mut self,
        binding: &ShortcutBinding,
    ) -> Result<RegisteredShortcut, HotkeyError> {
        let effective = binding.shortcut.normalize_for_platform(Platform::MacOs);
        let mut spec = MacOsKeySpec::from_shortcut(effective);
        // The hotkey is a physical key. It stays the same key when the user
        // switches to another layout later.
        spec.virtual_keycode = virtual_keycode_on_current_layout(effective).map_err(|reason| {
            HotkeyError::UnsafeGlobalShortcut {
                shortcut: effective,
                reason,
            }
        })?;
        if let Some((existing_id, _)) = self.registered.iter().find(|(_, (_, _, s, _))| *s == spec)
        {
            return Err(HotkeyError::Conflict {
                id: binding.id.clone(),
                shortcut: effective,
                conflicting_id: Some(existing_id.clone()),
                detail: "Carbon RegisterEventHotKey: shortcut already registered".to_owned(),
            });
        }

        let carbon_id = self.next_carbon_id;
        self.next_carbon_id = self.next_carbon_id.wrapping_add(1).max(1);
        let mut hotkey_ref: EventHotKeyRef = std::ptr::null_mut();
        // SAFETY: `EventHotKeyID` is passed by value with the `repr(C)` layout Carbon
        // declares, `GetApplicationEventTarget` returns the process-lifetime
        // application target, and `hotkey_ref` is a live out-pointer.
        let status = unsafe {
            RegisterEventHotKey(
                u32::from(spec.virtual_keycode),
                spec.carbon_modifiers,
                EventHotKeyID {
                    signature: HOT_KEY_SIGNATURE,
                    id: carbon_id,
                },
                GetApplicationEventTarget(),
                0,
                &mut hotkey_ref,
            )
        };
        if status == EVENT_HOT_KEY_EXISTS_ERR {
            return Err(HotkeyError::Conflict {
                id: binding.id.clone(),
                shortcut: effective,
                conflicting_id: None,
                detail: "Carbon RegisterEventHotKey returned eventHotKeyExistsErr (-9878)"
                    .to_owned(),
            });
        }
        if status != 0 || hotkey_ref.is_null() {
            return Err(carbon_registration_error(effective, status));
        }

        let entry = RegisteredShortcut {
            id: binding.id.clone(),
            action: binding.action.clone(),
            requested: binding.shortcut,
            effective,
            description: binding.description.clone(),
            backend: BackendKind::MacOs,
            portal_trigger_description: None,
        };
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_carbon_id
            .insert(carbon_id, entry.clone());
        self.registered.insert(
            binding.id.clone(),
            (carbon_id, SendPtr(hotkey_ref), spec, entry.clone()),
        );
        Ok(entry)
    }

    pub(super) fn unregister(&mut self, id: &str) {
        if let Some((carbon_id, hotkey_ref, _, _)) = self.registered.remove(id) {
            self.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .by_carbon_id
                .remove(&carbon_id);
            if !hotkey_ref.0.is_null() {
                // SAFETY: `hotkey_ref` came from a successful `RegisterEventHotKey`
                // and has just been removed from `registered`, so it is still valid
                // and is unregistered exactly once.
                unsafe {
                    let _ = UnregisterEventHotKey(hotkey_ref.0);
                }
            }
        }
    }

    pub(super) fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        self.registered
            .values()
            .map(|(_, _, _, r)| r.clone())
            .collect()
    }

    pub(super) fn stop(&mut self) {
        for (_, (_, hotkey_ref, _, _)) in std::mem::take(&mut self.registered) {
            if !hotkey_ref.0.is_null() {
                // SAFETY: As in `unregister`: a live reference from Carbon that was
                // just taken out of `registered`, so it is unregistered exactly once.
                unsafe {
                    let _ = UnregisterEventHotKey(hotkey_ref.0);
                }
            }
        }
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_carbon_id
            .clear();
        if !self.handler_ref.0.is_null() {
            // SAFETY: `handler_ref` came from a successful `InstallEventHandler`, and
            // `MacOsBackend::stop()` takes this state out of its `Option` first, so the
            // handler is removed only once.
            unsafe {
                let _ = RemoveEventHandler(self.handler_ref.0);
            }
        }
        if !self.user_data_ptr.0.is_null() {
            // SAFETY: Handler has been removed above, so Carbon will not
            // invoke `hotkey_event_handler` again.
            unsafe {
                drop(Arc::from_raw(
                    self.user_data_ptr.0 as *const Mutex<MacOsCallbackState>,
                ));
            }
        }
    }
}
