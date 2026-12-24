//! Reads the current keyboard layout, to find the key that types a character.

use std::ffi::c_void;

use super::macos::{MacOsKeyLevel, keycode_to_macos_vk, resolve_vk_on_layout};
use super::{GlobalShortcut, Modifiers};

const K_UC_KEY_ACTION_DOWN: u16 = 0;
/// Makes a dead key type its own character, as if it were pressed twice.
const K_UC_KEY_TRANSLATE_NO_DEAD_KEYS_MASK: u32 = 1;

// Carbon modifier flags, shifted right by 8 as `UCKeyTranslate` expects them.
const COMMAND: u32 = 1;
const SHIFT: u32 = 2;
const OPTION: u32 = 8;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: *const c_void;
    fn TISCopyCurrentKeyboardLayoutInputSource() -> *mut c_void;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *mut c_void;
    fn TISGetInputSourceProperty(source: *mut c_void, key: *const c_void) -> *const c_void;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const c_void,
        virtual_keycode: u16,
        action: u16,
        modifiers: u32,
        keyboard_type: u32,
        options: u32,
        dead_key_state: *mut u32,
        max_length: usize,
        actual_length: *mut usize,
        characters: *mut u16,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
    fn CFRelease(object: *const c_void);
}

/// A keyboard input source that has Unicode layout data.
struct KeyboardLayout {
    /// Owned reference that keeps `data` alive.
    source: *mut c_void,
    data: *const c_void,
}

impl Drop for KeyboardLayout {
    fn drop(&mut self) {
        // SAFETY: `source` is a reference that this value owns.
        unsafe { CFRelease(self.source) };
    }
}

impl KeyboardLayout {
    /// Takes over `source`, an owned input source or null.
    fn from_owned_source(source: *mut c_void) -> Option<Self> {
        if source.is_null() {
            return None;
        }
        let mut layout = Self {
            source,
            data: std::ptr::null(),
        };
        // SAFETY: `source` is a live input source. The data belongs to it.
        let data = unsafe { TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData) };
        if data.is_null() {
            return None;
        }
        // SAFETY: this property is a `CFData`.
        layout.data = unsafe { CFDataGetBytePtr(data) }.cast();
        (!layout.data.is_null()).then_some(layout)
    }

    /// Returns the character that a key types, if it types exactly one.
    fn typed(&self, virtual_keycode: u16, modifiers: u32) -> Option<char> {
        let mut dead_key_state = 0;
        let mut length = 0;
        let mut characters = [0u16; 4];
        // SAFETY: `data` is the layout of the live `source`, and the lengths
        // describe the buffer.
        let status = unsafe {
            UCKeyTranslate(
                self.data,
                virtual_keycode,
                K_UC_KEY_ACTION_DOWN,
                modifiers,
                u32::from(LMGetKbdType()),
                K_UC_KEY_TRANSLATE_NO_DEAD_KEYS_MASK,
                &mut dead_key_state,
                characters.len(),
                &mut length,
                characters.as_mut_ptr(),
            )
        };
        let typed = characters.get(..length).filter(|_| status == 0)?;
        let mut typed = char::decode_utf16(typed.iter().copied());
        match (typed.next(), typed.next()) {
            (Some(Ok(character)), None) => Some(character),
            _ => None,
        }
    }

    fn resolve(&self, shortcut: GlobalShortcut) -> Result<Option<u16>, String> {
        // Some layouts have other keys while Command is held, such as
        // "Dvorak - QWERTY ⌘". Layouts for another script use Latin letters then,
        // and GPUI names their keys by those letters for every shortcut.
        let is_ascii = |modifiers| self.typed(0, modifiers).is_some_and(|c| c.is_ascii());
        let uses_command_keys =
            shortcut.modifiers.contains(Modifiers::SUPER) || (!is_ascii(0) && is_ascii(COMMAND));
        let command = if uses_command_keys { COMMAND } else { 0 };
        resolve_vk_on_layout(shortcut.key, |virtual_keycode, level| {
            let level = match level {
                MacOsKeyLevel::Plain => 0,
                MacOsKeyLevel::Shift => SHIFT,
                MacOsKeyLevel::Option => OPTION,
                MacOsKeyLevel::OptionShift => OPTION | SHIFT,
            };
            self.typed(virtual_keycode, command | level)
        })
    }
}

/// Finds the virtual keycode of the key that types the character of `shortcut`,
/// a shortcut that is normalized for macOS, or says why there is no such key.
///
/// Must run on the main thread, like every call to Text Input Sources.
pub(super) fn virtual_keycode_on_current_layout(shortcut: GlobalShortcut) -> Result<u16, String> {
    let name = shortcut.key.canonical_name();
    if name.chars().count() != 1 {
        // Keys such as Space and F5 have the same code on every layout.
        return Ok(keycode_to_macos_vk(shortcut.key));
    }
    // SAFETY: both calls take no arguments and return an owned reference or null.
    let sources = unsafe {
        [
            TISCopyCurrentKeyboardLayoutInputSource(),
            // For a layout without Latin letters, the one that macOS uses for them.
            TISCopyCurrentASCIICapableKeyboardLayoutInputSource(),
        ]
    };
    let layouts = sources.map(KeyboardLayout::from_owned_source);
    for layout in layouts.iter().flatten() {
        if let Some(virtual_keycode) = layout.resolve(shortcut)? {
            return Ok(virtual_keycode);
        }
    }
    Err(format!(
        "the current keyboard layout has no '{name}' key. Choose another key"
    ))
}
