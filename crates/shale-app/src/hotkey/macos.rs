//! macOS Carbon virtual keycodes, user guidance, dispatch helper, and [`MacOsBackend`].

use std::collections::BTreeMap;

#[cfg(target_os = "macos")]
use super::macos_carbon::MacOsNativeState;
use super::{
    BackendAvailability, BackendKind, GlobalShortcut, HotkeyBackend, HotkeyError, HotkeyEvent,
    HotkeyEventSink, KeyCode, Modifiers, Platform, RegisteredShortcut, ShortcutBinding,
};

/// macOS Carbon virtual keycode and modifier encoding.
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

/// Modifiers that change the character of a key, besides Command.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MacOsKeyLevel {
    Plain,
    Shift,
    Option,
    OptionShift,
}

/// Finds the virtual keycode of the key that types `key` on a keyboard layout.
///
/// `kVK_ANSI_*` codes are positions on a US keyboard, so [`keycode_to_macos_vk`]
/// is right only for the keys that have a name and no character. `typed` returns
/// what a virtual keycode types on the layout. `Ok(None)` means that the layout
/// cannot type the character at all, as with a layout for another script.
#[cfg(any(target_os = "macos", test))]
pub(super) fn resolve_vk_on_layout(
    key: KeyCode,
    typed: impl Fn(u16, MacOsKeyLevel) -> Option<char>,
) -> Result<Option<u16>, String> {
    let name = key.canonical_name();
    let mut characters = name.chars();
    let (Some(character), None) = (characters.next(), characters.next()) else {
        return Ok(Some(keycode_to_macos_vk(key)));
    };
    let character = character.to_ascii_lowercase();
    // The main block (0x00 to 0x32) and the two extra keys of Japanese keyboards.
    // The numeric keypad is left out, because it repeats characters of the block.
    let keys = || (0x00..=0x32).chain([0x5d, 0x5e]);

    let direct: Vec<u16> = keys()
        .filter(|vk| typed(*vk, MacOsKeyLevel::Plain) == Some(character))
        .collect();
    match direct[..] {
        [vk] => return Ok(Some(vk)),
        [] => {}
        _ => {
            return Err(format!(
                "the current keyboard layout has more than one '{name}' key, and Shale cannot \
                 tell which one you mean. Choose another key"
            ));
        }
    }
    let needs_modifier = [
        MacOsKeyLevel::Shift,
        MacOsKeyLevel::Option,
        MacOsKeyLevel::OptionShift,
    ]
    .into_iter()
    .any(|level| keys().any(|vk| typed(vk, level) == Some(character)));
    if needs_modifier {
        return Err(format!(
            "'{name}' is typed with ⇧ or ⌥ on the current keyboard layout. Choose a key that \
             types its character without them"
        ));
    }
    Ok(None)
}

/// Returns what to do when the global shortcut does not work on macOS.
///
/// Carbon `RegisterEventHotKey` needs no privacy permission, so this must never
/// ask for Accessibility or Input Monitoring access.
#[must_use]
pub fn macos_hotkey_guidance() -> String {
    "Shale needs no privacy permission for this. Choose another shortcut in Settings -> Keybindings, or check whether another app already uses it. ⌘⇧Space opens Quick Ask while Shale is focused.".to_owned()
}

/// Explains why Carbon `RegisterEventHotKey` refused `shortcut` with `status`.
///
/// Some macOS 15 versions refuse shortcuts whose only modifiers are Option or
/// Option+Shift, with a status that says nothing about the cause. Other versions
/// accept them, so this is decided by the refusal and not by the version.
#[cfg(any(target_os = "macos", test))]
pub(super) fn carbon_registration_error(shortcut: GlobalShortcut, status: i32) -> HotkeyError {
    let modifiers = shortcut.normalize_for_platform(Platform::MacOs).modifiers;
    if modifiers == Modifiers::ALT || modifiers == Modifiers::ALT | Modifiers::SHIFT {
        return HotkeyError::ReservedShortcut {
            shortcut,
            reason: format!(
                "this macOS version does not allow global shortcuts that use only ⌥ or ⌥⇧ as modifiers. Add ⌘ or ⌃ to {}",
                shortcut.format_for_platform(Platform::MacOs)
            ),
        };
    }
    HotkeyError::BackendFailure {
        backend: BackendKind::MacOs,
        detail: format!("Carbon RegisterEventHotKey failed with OSStatus {status}"),
    }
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
#[derive(Default)]
pub struct MacOsBackend {
    #[cfg(target_os = "macos")]
    native: Option<MacOsNativeState>,
}

impl MacOsBackend {
    /// Creates a macOS backend that is not started yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Drop for MacOsBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl HotkeyBackend for MacOsBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::MacOs
    }

    fn platform(&self) -> Platform {
        Platform::MacOs
    }

    fn availability(&self) -> BackendAvailability {
        #[cfg(target_os = "macos")]
        {
            BackendAvailability::Available
        }
        #[cfg(not(target_os = "macos"))]
        {
            BackendAvailability::Unavailable {
                reason: "macOS Carbon global hotkey backend is only supported on macOS".to_owned(),
                fallback_instructions: macos_hotkey_guidance(),
            }
        }
    }

    fn start(&mut self, sink: HotkeyEventSink) -> Result<(), HotkeyError> {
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
                fallback_instructions: macos_hotkey_guidance(),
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
                    fallback_instructions: macos_hotkey_guidance(),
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
                fallback_instructions: macos_hotkey_guidance(),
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
