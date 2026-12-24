//! Windows `RegisterHotKey` virtual-key encoding and [`WindowsBackend`] adapter.

use super::status::generic_fallback_instructions;
#[cfg(target_os = "windows")]
use super::win32_hotkey::WindowsNativeState;
use super::{
    BackendAvailability, BackendKind, GlobalShortcut, HotkeyBackend, HotkeyError, HotkeyEventSink,
    KeyCode, Modifiers, Platform, RegisteredShortcut, ShortcutBinding,
};

/// Win32 `RegisterHotKey` virtual key and modifier encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowsKeySpec {
    pub mod_flags: u32,
    pub vk_code: u32,
}

impl WindowsKeySpec {
    pub const MOD_ALT: u32 = 0x0001;
    pub const MOD_CONTROL: u32 = 0x0002;
    pub const MOD_SHIFT: u32 = 0x0004;
    pub const MOD_WIN: u32 = 0x0008;
    pub const MOD_NOREPEAT: u32 = 0x4000;

    /// Encodes a [`GlobalShortcut`] for Win32 `RegisterHotKey` (with `MOD_NOREPEAT`).
    #[must_use]
    pub const fn from_shortcut(shortcut: GlobalShortcut) -> Self {
        let normalized = shortcut.normalize_for_platform(Platform::Windows);
        let mut mods = Self::MOD_NOREPEAT;
        if normalized.modifiers.contains(Modifiers::ALT) {
            mods |= Self::MOD_ALT;
        }
        if normalized.modifiers.contains(Modifiers::CTRL) {
            mods |= Self::MOD_CONTROL;
        }
        if normalized.modifiers.contains(Modifiers::SHIFT) {
            mods |= Self::MOD_SHIFT;
        }
        if normalized.modifiers.contains(Modifiers::SUPER) {
            mods |= Self::MOD_WIN;
        }
        Self {
            mod_flags: mods,
            vk_code: keycode_to_windows_vk(normalized.key),
        }
    }
}

/// Maps a [`KeyCode`] to its Win32 `VK_*` virtual-key code on a US layout.
#[must_use]
pub const fn keycode_to_windows_vk(key: KeyCode) -> u32 {
    match key {
        KeyCode::A => 0x41,
        KeyCode::B => 0x42,
        KeyCode::C => 0x43,
        KeyCode::D => 0x44,
        KeyCode::E => 0x45,
        KeyCode::F => 0x46,
        KeyCode::G => 0x47,
        KeyCode::H => 0x48,
        KeyCode::I => 0x49,
        KeyCode::J => 0x4a,
        KeyCode::K => 0x4b,
        KeyCode::L => 0x4c,
        KeyCode::M => 0x4d,
        KeyCode::N => 0x4e,
        KeyCode::O => 0x4f,
        KeyCode::P => 0x50,
        KeyCode::Q => 0x51,
        KeyCode::R => 0x52,
        KeyCode::S => 0x53,
        KeyCode::T => 0x54,
        KeyCode::U => 0x55,
        KeyCode::V => 0x56,
        KeyCode::W => 0x57,
        KeyCode::X => 0x58,
        KeyCode::Y => 0x59,
        KeyCode::Z => 0x5a,
        KeyCode::Digit0 => 0x30,
        KeyCode::Digit1 => 0x31,
        KeyCode::Digit2 => 0x32,
        KeyCode::Digit3 => 0x33,
        KeyCode::Digit4 => 0x34,
        KeyCode::Digit5 => 0x35,
        KeyCode::Digit6 => 0x36,
        KeyCode::Digit7 => 0x37,
        KeyCode::Digit8 => 0x38,
        KeyCode::Digit9 => 0x39,
        KeyCode::F1 => 0x70,
        KeyCode::F2 => 0x71,
        KeyCode::F3 => 0x72,
        KeyCode::F4 => 0x73,
        KeyCode::F5 => 0x74,
        KeyCode::F6 => 0x75,
        KeyCode::F7 => 0x76,
        KeyCode::F8 => 0x77,
        KeyCode::F9 => 0x78,
        KeyCode::F10 => 0x79,
        KeyCode::F11 => 0x7a,
        KeyCode::F12 => 0x7b,
        KeyCode::Space => 0x20,
        KeyCode::Enter => 0x0d,
        KeyCode::Tab => 0x09,
        KeyCode::Escape => 0x1b,
        KeyCode::Backspace => 0x08,
        KeyCode::Delete => 0x2e,
        KeyCode::Insert => 0x2d,
        KeyCode::Home => 0x24,
        KeyCode::End => 0x23,
        KeyCode::PageUp => 0x21,
        KeyCode::PageDown => 0x22,
        KeyCode::ArrowLeft => 0x25,
        KeyCode::ArrowUp => 0x26,
        KeyCode::ArrowRight => 0x27,
        KeyCode::ArrowDown => 0x28,
        KeyCode::Minus => 0xbd,
        KeyCode::Equal => 0xbb,
        KeyCode::BracketLeft => 0xdb,
        KeyCode::BracketRight => 0xdd,
        KeyCode::Backslash => 0xdc,
        KeyCode::Semicolon => 0xba,
        KeyCode::Quote => 0xde,
        KeyCode::Comma => 0xbc,
        KeyCode::Period => 0xbe,
        KeyCode::Slash => 0xbf,
        KeyCode::Backquote => 0xc0,
    }
}

/// Finds the virtual key that types `key` on a keyboard layout.
///
/// Letters, digits, and named keys have the same code on every layout, but the
/// `VK_OEM_*` codes of punctuation belong to different characters on each one.
/// `scan` is `VkKeyScanExW` for that layout: the virtual key in the low byte and
/// the modifiers needed to type the character in the high byte, or `-1`.
#[cfg(any(target_os = "windows", test))]
pub(super) fn resolve_vk_on_layout(
    key: KeyCode,
    scan: impl FnOnce(u16) -> i16,
) -> Result<u32, String> {
    let name = key.canonical_name();
    let &[character] = name.as_bytes() else {
        return Ok(keycode_to_windows_vk(key));
    };
    if character.is_ascii_alphanumeric() {
        return Ok(keycode_to_windows_vk(key));
    }
    let scanned = scan(u16::from(character));
    if scanned == -1 {
        return Err(format!(
            "the active keyboard layout has no '{name}' key. Choose another key"
        ));
    }
    let [virtual_key, modifiers] = scanned.to_le_bytes();
    if modifiers != 0 {
        return Err(format!(
            "'{name}' is typed with Shift or AltGr on the active keyboard layout. Choose a key \
             that types its character without them"
        ));
    }
    Ok(u32::from(virtual_key))
}

/// Windows `RegisterHotKey` dedicated message-loop backend adapter.
pub struct WindowsBackend {
    desktop_available: bool,
    #[cfg(target_os = "windows")]
    next_atom_id: i32,
    #[cfg(target_os = "windows")]
    native: Option<WindowsNativeState>,
}

impl WindowsBackend {
    /// Creates a Windows backend with an explicit desktop availability flag.
    #[must_use]
    pub fn with_availability(desktop_available: bool) -> Self {
        Self {
            desktop_available,
            #[cfg(target_os = "windows")]
            next_atom_id: 1,
            #[cfg(target_os = "windows")]
            native: None,
        }
    }

    /// Creates a Windows backend probing host availability.
    #[must_use]
    pub fn new() -> Self {
        Self::with_availability(probe_windows_desktop())
    }

    /// Dispatches a `WM_HOTKEY` message with `hotkey_atom_id` to the sink.
    pub fn dispatch_wm_hotkey(&self, hotkey_atom_id: i32) -> bool {
        #[cfg(target_os = "windows")]
        {
            let Some(native) = &self.native else {
                return false;
            };
            native.dispatch_wm_hotkey(hotkey_atom_id)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = hotkey_atom_id;
            false
        }
    }

    /// Returns the Win32 `RegisterHotKey` atom ID assigned to `id`, if registered.
    #[must_use]
    pub fn atom_id_for(&self, id: &str) -> Option<i32> {
        #[cfg(target_os = "windows")]
        {
            let native = self.native.as_ref()?;
            native.atom_id_for(id)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = id;
            None
        }
    }
}

impl Default for WindowsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WindowsBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(target_os = "windows")]
fn probe_windows_desktop() -> bool {
    true
}

#[cfg(not(target_os = "windows"))]
fn probe_windows_desktop() -> bool {
    false
}

impl HotkeyBackend for WindowsBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Windows
    }

    fn platform(&self) -> Platform {
        Platform::Windows
    }

    fn availability(&self) -> BackendAvailability {
        if !self.desktop_available {
            return BackendAvailability::Unavailable {
                reason: "Windows interactive desktop station is unavailable".to_owned(),
                fallback_instructions: generic_fallback_instructions(
                    Platform::Windows,
                    BackendKind::Windows,
                ),
            };
        }
        #[cfg(target_os = "windows")]
        {
            BackendAvailability::Available
        }
        #[cfg(not(target_os = "windows"))]
        {
            BackendAvailability::Unavailable {
                reason: "Windows RegisterHotKey backend is only supported on Windows".to_owned(),
                fallback_instructions: generic_fallback_instructions(
                    Platform::Windows,
                    BackendKind::Windows,
                ),
            }
        }
    }

    fn start(&mut self, sink: HotkeyEventSink) -> Result<(), HotkeyError> {
        if !self.desktop_available {
            return Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::Windows,
                reason: "Windows desktop message loop unavailable".to_owned(),
                fallback_instructions: generic_fallback_instructions(
                    Platform::Windows,
                    BackendKind::Windows,
                ),
            });
        }
        #[cfg(target_os = "windows")]
        {
            if self.native.is_some() {
                return Ok(());
            }
            self.native = Some(WindowsNativeState::start(sink)?);
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = sink;
            Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::Windows,
                reason: "Windows RegisterHotKey backend is only supported on Windows".to_owned(),
                fallback_instructions: generic_fallback_instructions(
                    Platform::Windows,
                    BackendKind::Windows,
                ),
            })
        }
    }

    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        #[cfg(target_os = "windows")]
        {
            let Some(native) = &self.native else {
                return Err(HotkeyError::PortalUnavailable {
                    backend: BackendKind::Windows,
                    reason: "Windows hotkey backend is not started".to_owned(),
                    fallback_instructions: generic_fallback_instructions(
                        Platform::Windows,
                        BackendKind::Windows,
                    ),
                });
            };
            native.register(&mut self.next_atom_id, binding)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = binding;
            Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::Windows,
                reason: "Windows RegisterHotKey backend is only supported on Windows".to_owned(),
                fallback_instructions: generic_fallback_instructions(
                    Platform::Windows,
                    BackendKind::Windows,
                ),
            })
        }
    }

    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        #[cfg(target_os = "windows")]
        {
            if let Some(native) = &self.native {
                native.unregister(id);
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = id;
        }
        Ok(())
    }

    fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        #[cfg(target_os = "windows")]
        {
            if let Some(native) = &self.native {
                return native.active_bindings();
            }
        }
        Vec::new()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        #[cfg(target_os = "windows")]
        {
            if let Some(mut native) = self.native.take() {
                native.stop();
            }
        }
        Ok(())
    }
}
