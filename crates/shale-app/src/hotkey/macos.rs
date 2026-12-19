//! macOS Carbon virtual keycodes, permission guidance, dispatch helper, and [`MacOsBackend`].

use std::collections::BTreeMap;

#[cfg(target_os = "macos")]
use super::macos_carbon::MacOsNativeState;
use super::{
    BackendAvailability, BackendKind, GlobalShortcut, HotkeyBackend, HotkeyError, HotkeyEvent,
    HotkeyEventSink, KeyCode, Modifiers, Platform, RegisteredShortcut, ShortcutBinding,
};

/// macOS Accessibility / Input Monitoring permission state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacOsPermissionState {
    Granted,
    Denied,
    Unknown,
}

/// macOS Carbon/CGEvent virtual keycode and modifier encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MacOsKeySpec {
    pub virtual_keycode: u16,
    pub carbon_modifiers: u32,
}

impl MacOsKeySpec {
    pub const CMD_KEY: u32 = 1 << 8;
    pub const SHIFT_KEY: u32 = 1 << 9;
    pub const OPTION_KEY: u32 = 1 << 11;
    pub const CONTROL_KEY: u32 = 1 << 12;

    /// Encodes a [`GlobalShortcut`] into macOS Carbon virtual keycode and modifier flags.
    #[must_use]
    pub const fn from_shortcut(shortcut: GlobalShortcut) -> Self {
        let normalized = shortcut.normalize_for_platform(Platform::MacOs);
        let mut mods = 0u32;
        if normalized.modifiers.contains(Modifiers::SUPER) {
            mods |= Self::CMD_KEY;
        }
        if normalized.modifiers.contains(Modifiers::SHIFT) {
            mods |= Self::SHIFT_KEY;
        }
        if normalized.modifiers.contains(Modifiers::ALT) {
            mods |= Self::OPTION_KEY;
        }
        if normalized.modifiers.contains(Modifiers::CTRL) {
            mods |= Self::CONTROL_KEY;
        }
        Self {
            virtual_keycode: keycode_to_macos_vk(normalized.key),
            carbon_modifiers: mods,
        }
    }
}

/// Maps a [`KeyCode`] to its macOS `HIToolbox/Events.h` virtual keycode (`kVK_*`).
#[must_use]
pub const fn keycode_to_macos_vk(key: KeyCode) -> u16 {
    match key {
        KeyCode::A => 0x00,
        KeyCode::S => 0x01,
        KeyCode::D => 0x02,
        KeyCode::F => 0x03,
        KeyCode::H => 0x04,
        KeyCode::G => 0x05,
        KeyCode::Z => 0x06,
        KeyCode::X => 0x07,
        KeyCode::C => 0x08,
        KeyCode::V => 0x09,
        KeyCode::B => 0x0b,
        KeyCode::Q => 0x0c,
        KeyCode::W => 0x0d,
        KeyCode::E => 0x0e,
        KeyCode::R => 0x0f,
        KeyCode::Y => 0x10,
        KeyCode::T => 0x11,
        KeyCode::Digit1 => 0x12,
        KeyCode::Digit2 => 0x13,
        KeyCode::Digit3 => 0x14,
        KeyCode::Digit4 => 0x15,
        KeyCode::Digit6 => 0x16,
        KeyCode::Digit5 => 0x17,
        KeyCode::Equal => 0x18,
        KeyCode::Digit9 => 0x19,
        KeyCode::Digit7 => 0x1a,
        KeyCode::Minus => 0x1b,
        KeyCode::Digit8 => 0x1c,
        KeyCode::Digit0 => 0x1d,
        KeyCode::BracketRight => 0x1e,
        KeyCode::O => 0x1f,
        KeyCode::U => 0x20,
        KeyCode::BracketLeft => 0x21,
        KeyCode::I => 0x22,
        KeyCode::P => 0x23,
        KeyCode::Enter => 0x24,
        KeyCode::L => 0x25,
        KeyCode::J => 0x26,
        KeyCode::Quote => 0x27,
        KeyCode::K => 0x28,
        KeyCode::Semicolon => 0x29,
        KeyCode::Backslash => 0x2a,
        KeyCode::Comma => 0x2b,
        KeyCode::Slash => 0x2c,
        KeyCode::N => 0x2d,
        KeyCode::M => 0x2e,
        KeyCode::Period => 0x2f,
        KeyCode::Tab => 0x30,
        KeyCode::Space => 0x31,
        KeyCode::Backquote => 0x32,
        KeyCode::Backspace => 0x33,
        KeyCode::Escape => 0x35,
        KeyCode::F1 => 0x7a,
        KeyCode::F2 => 0x78,
        KeyCode::F3 => 0x63,
        KeyCode::F4 => 0x76,
        KeyCode::F5 => 0x60,
        KeyCode::F6 => 0x61,
        KeyCode::F7 => 0x62,
        KeyCode::F8 => 0x64,
        KeyCode::F9 => 0x65,
        KeyCode::F10 => 0x6d,
        KeyCode::F11 => 0x67,
        KeyCode::F12 => 0x6f,
        KeyCode::Insert => 0x72,
        KeyCode::Home => 0x73,
        KeyCode::PageUp => 0x74,
        KeyCode::Delete => 0x75,
        KeyCode::End => 0x77,
        KeyCode::PageDown => 0x79,
        KeyCode::ArrowLeft => 0x7b,
        KeyCode::ArrowRight => 0x7c,
        KeyCode::ArrowDown => 0x7d,
        KeyCode::ArrowUp => 0x7e,
    }
}

/// Returns actionable macOS Accessibility / Input Monitoring setup instructions.
#[must_use]
pub fn macos_permission_guidance() -> String {
    "Grant Accessibility and Input Monitoring access in System Settings -> Privacy & Security -> Accessibility (and Input Monitoring) for Shale, then toggle Global Shortcuts back on. Until granted, use ⌘⇧Space while Shale is focused.".to_owned()
}

/// Carbon `noErr` (`0`) returned when a Shale hotkey event is handled.
pub const CARBON_NO_ERR: i32 = 0;
/// Carbon `eventNotHandledErr` (`-9874`) returned when an event does not belong
/// to Shale so other handlers on `GetApplicationEventTarget()` still see it.
pub const CARBON_EVENT_NOT_HANDLED_ERR: i32 = -9874;
/// Four-character Carbon hotkey signature (`'SHAL'`) identifying Shale hotkeys.
pub const CARBON_HOT_KEY_SIGNATURE: u32 = u32::from_be_bytes(*b"SHAL");

/// Dispatches a decoded Carbon `EventHotKeyID` against Shale's active bindings.
///
/// Returns [`CARBON_NO_ERR`] (`0`) only when `signature` matches
/// [`CARBON_HOT_KEY_SIGNATURE`] and `carbon_id` is registered in `by_carbon_id`.
/// Otherwise returns [`CARBON_EVENT_NOT_HANDLED_ERR`] (`-9874`) so unrelated
/// Carbon hotkeys are never swallowed.
#[must_use]
pub fn dispatch_macos_carbon_hotkey(
    signature: u32,
    carbon_id: u32,
    by_carbon_id: &BTreeMap<u32, RegisteredShortcut>,
    sink: &HotkeyEventSink,
) -> i32 {
    if signature != CARBON_HOT_KEY_SIGNATURE {
        return CARBON_EVENT_NOT_HANDLED_ERR;
    }
    if let Some(registered) = by_carbon_id.get(&carbon_id) {
        sink.emit(HotkeyEvent::Triggered {
            id: registered.id.clone(),
            action: registered.action.clone(),
            shortcut: registered.effective,
            backend: BackendKind::MacOs,
            timestamp_ms: None,
        });
        CARBON_NO_ERR
    } else {
        CARBON_EVENT_NOT_HANDLED_ERR
    }
}

/// macOS Carbon global hotkey backend adapter.
pub struct MacOsBackend {
    permission: MacOsPermissionState,
    #[cfg(target_os = "macos")]
    native: Option<MacOsNativeState>,
}

impl MacOsBackend {
    /// Creates a macOS backend with an explicit Accessibility permission state.
    #[must_use]
    pub fn with_permission(permission: MacOsPermissionState) -> Self {
        Self {
            permission,
            #[cfg(target_os = "macos")]
            native: None,
        }
    }

    /// Creates a macOS backend probing the host permission state.
    #[must_use]
    pub fn new() -> Self {
        Self::with_permission(probe_macos_permission())
    }
}

impl Default for MacOsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for MacOsBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(target_os = "macos")]
fn probe_macos_permission() -> MacOsPermissionState {
    // Carbon RegisterEventHotKey does not require Accessibility permissions.
    MacOsPermissionState::Granted
}

#[cfg(not(target_os = "macos"))]
fn probe_macos_permission() -> MacOsPermissionState {
    MacOsPermissionState::Denied
}

impl HotkeyBackend for MacOsBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::MacOs
    }

    fn platform(&self) -> Platform {
        Platform::MacOs
    }

    fn availability(&self) -> BackendAvailability {
        match self.permission {
            MacOsPermissionState::Denied => BackendAvailability::Unavailable {
                reason: "macOS Accessibility / Input Monitoring permission is not granted"
                    .to_owned(),
                fallback_instructions: macos_permission_guidance(),
            },
            MacOsPermissionState::Unknown => BackendAvailability::Unavailable {
                reason: "macOS Accessibility permission state could not be verified".to_owned(),
                fallback_instructions: macos_permission_guidance(),
            },
            MacOsPermissionState::Granted => {
                #[cfg(target_os = "macos")]
                {
                    BackendAvailability::Available
                }
                #[cfg(not(target_os = "macos"))]
                {
                    BackendAvailability::Unavailable {
                        reason: "macOS Carbon global hotkey backend is only supported on macOS"
                            .to_owned(),
                        fallback_instructions: macos_permission_guidance(),
                    }
                }
            }
        }
    }

    fn start(&mut self, sink: HotkeyEventSink) -> Result<(), HotkeyError> {
        if self.permission != MacOsPermissionState::Granted {
            return Err(HotkeyError::PermissionDenied {
                backend: BackendKind::MacOs,
                detail: "Accessibility / Input Monitoring permission required".to_owned(),
                fallback_instructions: macos_permission_guidance(),
            });
        }
        #[cfg(target_os = "macos")]
        {
            if self.native.is_some() {
                return Ok(());
            }
            self.native = Some(MacOsNativeState::start(sink)?);
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = sink;
            Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::MacOs,
                reason: "macOS Carbon global hotkey backend is only supported on macOS".to_owned(),
                fallback_instructions: macos_permission_guidance(),
            })
        }
    }

    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        #[cfg(target_os = "macos")]
        {
            let Some(native) = &mut self.native else {
                return Err(HotkeyError::PortalUnavailable {
                    backend: BackendKind::MacOs,
                    reason: "macOS Carbon hotkey backend is not started".to_owned(),
                    fallback_instructions: macos_permission_guidance(),
                });
            };
            native.register(binding)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = binding;
            Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::MacOs,
                reason: "macOS Carbon global hotkey backend is only supported on macOS".to_owned(),
                fallback_instructions: macos_permission_guidance(),
            })
        }
    }

    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        #[cfg(target_os = "macos")]
        {
            if let Some(native) = &mut self.native {
                native.unregister(id);
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = id;
        }
        Ok(())
    }

    fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        #[cfg(target_os = "macos")]
        {
            if let Some(native) = &self.native {
                return native.active_bindings();
            }
        }
        Vec::new()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        #[cfg(target_os = "macos")]
        {
            if let Some(mut native) = self.native.take() {
                native.stop();
            }
        }
        Ok(())
    }
}
