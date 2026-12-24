//! Linux X11 key-grab specification and [`X11Backend`] adapter.

use super::status::generic_fallback_instructions;
#[cfg(target_os = "linux")]
use super::x11_native::{X11NativeState, probe_x11_display};
use super::{
    BackendAvailability, BackendKind, GlobalShortcut, HotkeyBackend, HotkeyError, HotkeyEventSink,
    KeyCode, Modifiers, Platform, RegisteredShortcut, SessionEnv, ShortcutBinding,
};

/// X11 modifier mask and keysym encoding for `XGrabKey`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct X11KeySpec {
    pub modifier_mask: u16,
    pub keysym: u32,
    /// Modifier permutations needed to ignore CapsLock (`LockMask`) and NumLock
    /// (`Mod2Mask`, unless [`Self::with_num_lock_mask`] says otherwise).
    pub ignore_lock_masks: [u16; 4],
}

impl X11KeySpec {
    pub const SHIFT_MASK: u16 = 1 << 0;
    pub const LOCK_MASK: u16 = 1 << 1;
    pub const CONTROL_MASK: u16 = 1 << 2;
    pub const MOD1_MASK: u16 = 1 << 3;
    pub const MOD2_MASK: u16 = 1 << 4;
    pub const MOD4_MASK: u16 = 1 << 6;

    /// Encodes a [`GlobalShortcut`] into an X11 modifier bitmask and keysym.
    #[must_use]
    pub const fn from_shortcut(shortcut: GlobalShortcut) -> Self {
        let normalized = shortcut.normalize_for_platform(Platform::Linux);
        let mut mask = 0u16;
        if normalized.modifiers.contains(Modifiers::SHIFT) {
            mask |= Self::SHIFT_MASK;
        }
        if normalized.modifiers.contains(Modifiers::CTRL) {
            mask |= Self::CONTROL_MASK;
        }
        if normalized.modifiers.contains(Modifiers::ALT) {
            mask |= Self::MOD1_MASK;
        }
        if normalized.modifiers.contains(Modifiers::SUPER) {
            mask |= Self::MOD4_MASK;
        }
        Self {
            modifier_mask: mask,
            keysym: keycode_to_x11_keysym(normalized.key),
            ignore_lock_masks: [mask; 4],
        }
        .with_num_lock_mask(Self::MOD2_MASK)
    }

    /// Ignores NumLock on the modifier that the X server assigns to it, or on
    /// none if `num_lock_mask` is `0`.
    #[must_use]
    pub const fn with_num_lock_mask(self, num_lock_mask: u16) -> Self {
        let mask = self.modifier_mask;
        Self {
            ignore_lock_masks: [
                mask,
                mask | Self::LOCK_MASK,
                mask | num_lock_mask,
                mask | Self::LOCK_MASK | num_lock_mask,
            ],
            ..self
        }
    }
}

/// The keysyms of one key: an entry for each keyboard group (a layout that is
/// loaded now), with the keysyms for no modifier, Shift, AltGr, and AltGr+Shift.
#[cfg(any(target_os = "linux", test))]
pub(super) type X11KeyGroups = Vec<Vec<u32>>;

/// Snapshot of the X server's keyboard and modifier mapping.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct X11Keymap {
    pub(super) min_keycode: u8,
    /// The keys from `min_keycode` on.
    pub(super) keys: Vec<X11KeyGroups>,
    /// Keycodes of the eight modifiers (Shift, Lock, Control, Mod1 to Mod5),
    /// with the same number of entries for each. Unused entries are `0`.
    pub(super) modifier_keycodes: Vec<u8>,
}

#[cfg(any(target_os = "linux", test))]
impl X11Keymap {
    const NUM_LOCK_KEYSYM: u32 = 0xff7f;

    fn keycodes(&self, matches: impl Fn(&X11KeyGroups) -> bool) -> Vec<u8> {
        (self.min_keycode..=u8::MAX)
            .zip(&self.keys)
            .filter(|(_, key)| matches(key))
            .map(|(keycode, _)| keycode)
            .collect()
    }

    /// Finds the keys to grab for `keysym`: those that give it without Shift or
    /// AltGr in `active_group`.
    ///
    /// The error says why the key that the user means is not known. GPUI does not
    /// report AltGr, so a character that one key types directly and another key
    /// types with AltGr does not tell which of the two was pressed.
    pub(super) fn resolve_keycodes(
        &self,
        keysym: u32,
        name: &str,
        active_group: u8,
    ) -> Result<Vec<u8>, String> {
        // A key with fewer groups than there are layouts repeats them.
        let levels = |key: &X11KeyGroups| -> Vec<u32> {
            key.get(usize::from(active_group) % key.len().max(1))
                .cloned()
                .unwrap_or_default()
        };
        let direct = self.keycodes(|key| levels(key).first() == Some(&keysym));
        let with_shift = self.keycodes(|key| levels(key).get(1) == Some(&keysym));
        let mut with_alt_gr = self.keycodes(|key| levels(key).iter().skip(2).any(|k| *k == keysym));
        with_alt_gr.retain(|keycode| !direct.contains(keycode));

        if !direct.is_empty() {
            return if with_alt_gr.is_empty() {
                Ok(direct)
            } else {
                Err(format!(
                    "the keyboard layout has more than one key for '{name}', one of them with \
                     AltGr, and Shale cannot tell which one you mean. Choose another key"
                ))
            };
        }
        if !with_shift.is_empty() || !with_alt_gr.is_empty() {
            return Err(format!(
                "'{name}' is typed with Shift or AltGr on the keyboard layout. Choose a key that \
                 types its character without them"
            ));
        }
        // The active layout may use another script. Its keys are then named after
        // the first other layout that has the character.
        let groups = self.keys.iter().map(Vec::len).max().unwrap_or(0);
        (0..groups)
            .map(|group| {
                self.keycodes(|key| {
                    key.get(group).and_then(|levels| levels.first()) == Some(&keysym)
                })
            })
            .find(|keycodes| !keycodes.is_empty())
            .ok_or_else(|| format!("the keyboard layout has no '{name}' key. Choose another key"))
    }

    /// Returns the mask of the modifier that holds NumLock, or `0` without one.
    pub(super) fn num_lock_mask(&self) -> u16 {
        let num_lock_keycodes =
            self.keycodes(|key| key.iter().flatten().any(|k| *k == Self::NUM_LOCK_KEYSYM));
        let keycodes_per_modifier = (self.modifier_keycodes.len() / 8).max(1);
        self.modifier_keycodes
            .chunks(keycodes_per_modifier)
            .take(8)
            .position(|keycodes| {
                keycodes
                    .iter()
                    .any(|keycode| num_lock_keycodes.contains(keycode))
            })
            .map_or(0, |modifier| 1 << modifier)
    }
}

/// Maps a [`KeyCode`] to its standard X11 keysym (`<X11/keysymdef.h>`).
#[must_use]
pub const fn keycode_to_x11_keysym(key: KeyCode) -> u32 {
    match key {
        KeyCode::A => 0x0061,
        KeyCode::B => 0x0062,
        KeyCode::C => 0x0063,
        KeyCode::D => 0x0064,
        KeyCode::E => 0x0065,
        KeyCode::F => 0x0066,
        KeyCode::G => 0x0067,
        KeyCode::H => 0x0068,
        KeyCode::I => 0x0069,
        KeyCode::J => 0x006a,
        KeyCode::K => 0x006b,
        KeyCode::L => 0x006c,
        KeyCode::M => 0x006d,
        KeyCode::N => 0x006e,
        KeyCode::O => 0x006f,
        KeyCode::P => 0x0070,
        KeyCode::Q => 0x0071,
        KeyCode::R => 0x0072,
        KeyCode::S => 0x0073,
        KeyCode::T => 0x0074,
        KeyCode::U => 0x0075,
        KeyCode::V => 0x0076,
        KeyCode::W => 0x0077,
        KeyCode::X => 0x0078,
        KeyCode::Y => 0x0079,
        KeyCode::Z => 0x007a,
        KeyCode::Digit0 => 0x0030,
        KeyCode::Digit1 => 0x0031,
        KeyCode::Digit2 => 0x0032,
        KeyCode::Digit3 => 0x0033,
        KeyCode::Digit4 => 0x0034,
        KeyCode::Digit5 => 0x0035,
        KeyCode::Digit6 => 0x0036,
        KeyCode::Digit7 => 0x0037,
        KeyCode::Digit8 => 0x0038,
        KeyCode::Digit9 => 0x0039,
        KeyCode::F1 => 0xffbe,
        KeyCode::F2 => 0xffbf,
        KeyCode::F3 => 0xffc0,
        KeyCode::F4 => 0xffc1,
        KeyCode::F5 => 0xffc2,
        KeyCode::F6 => 0xffc3,
        KeyCode::F7 => 0xffc4,
        KeyCode::F8 => 0xffc5,
        KeyCode::F9 => 0xffc6,
        KeyCode::F10 => 0xffc7,
        KeyCode::F11 => 0xffc8,
        KeyCode::F12 => 0xffc9,
        KeyCode::Space => 0x0020,
        KeyCode::Enter => 0xff0d,
        KeyCode::Tab => 0xff09,
        KeyCode::Escape => 0xff1b,
        KeyCode::Backspace => 0xff08,
        KeyCode::Delete => 0xffff,
        KeyCode::Insert => 0xff63,
        KeyCode::Home => 0xff50,
        KeyCode::End => 0xff57,
        KeyCode::PageUp => 0xff55,
        KeyCode::PageDown => 0xff56,
        KeyCode::ArrowUp => 0xff52,
        KeyCode::ArrowDown => 0xff54,
        KeyCode::ArrowLeft => 0xff51,
        KeyCode::ArrowRight => 0xff53,
        KeyCode::Minus => 0x002d,
        KeyCode::Equal => 0x003d,
        KeyCode::BracketLeft => 0x005b,
        KeyCode::BracketRight => 0x005d,
        KeyCode::Backslash => 0x005c,
        KeyCode::Semicolon => 0x003b,
        KeyCode::Quote => 0x0027,
        KeyCode::Comma => 0x002c,
        KeyCode::Period => 0x002e,
        KeyCode::Slash => 0x002f,
        KeyCode::Backquote => 0x0060,
    }
}

/// Linux X11 global key-grab backend adapter.
pub struct X11Backend {
    env: SessionEnv,
    #[cfg(target_os = "linux")]
    native: Option<X11NativeState>,
}

impl X11Backend {
    /// Creates an X11 hotkey backend inspecting `env`.
    #[must_use]
    pub fn new(env: SessionEnv) -> Self {
        Self {
            env,
            #[cfg(target_os = "linux")]
            native: None,
        }
    }

    /// Dispatches an X11 `KeyPress` event matching `spec` to the registered sink.
    pub fn dispatch_x11_keypress(&self, spec: X11KeySpec, timestamp_ms: u64) -> bool {
        #[cfg(target_os = "linux")]
        {
            let Some(native) = &self.native else {
                return false;
            };
            native.dispatch_keypress(spec, timestamp_ms)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (spec, timestamp_ms);
            false
        }
    }
}

impl Drop for X11Backend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl HotkeyBackend for X11Backend {
    fn kind(&self) -> BackendKind {
        BackendKind::X11
    }

    fn platform(&self) -> Platform {
        Platform::Linux
    }

    fn availability(&self) -> BackendAvailability {
        if self.env.x11_display.is_none() {
            return BackendAvailability::Unavailable {
                reason: "X11 DISPLAY environment variable is not set".to_owned(),
                fallback_instructions:
                    "No X11 display detected. Run inside an X11/Wayland desktop or bind `shale --quick-ask` in your window manager.".to_owned(),
            };
        }
        #[cfg(target_os = "linux")]
        {
            probe_x11_display(self.env.x11_display.as_deref())
        }
        #[cfg(not(target_os = "linux"))]
        {
            BackendAvailability::Unavailable {
                reason: "X11 global hotkey backend is only supported on Linux".to_owned(),
                fallback_instructions: generic_fallback_instructions(
                    Platform::Linux,
                    BackendKind::X11,
                ),
            }
        }
    }

    fn start(&mut self, sink: HotkeyEventSink) -> Result<(), HotkeyError> {
        let Some(display) = self.env.x11_display.as_deref() else {
            return Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::X11,
                reason: "X11 DISPLAY is unset".to_owned(),
                fallback_instructions: generic_fallback_instructions(
                    Platform::Linux,
                    BackendKind::X11,
                ),
            });
        };

        #[cfg(target_os = "linux")]
        {
            if self.native.is_some() {
                return Ok(());
            }
            self.native = Some(X11NativeState::start(display, sink)?);
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (sink, display);
            Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::X11,
                reason: "X11 global hotkey backend is only supported on Linux".to_owned(),
                fallback_instructions: generic_fallback_instructions(
                    Platform::Linux,
                    BackendKind::X11,
                ),
            })
        }
    }

    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        #[cfg(target_os = "linux")]
        {
            let Some(native) = &self.native else {
                return Err(HotkeyError::PortalUnavailable {
                    backend: BackendKind::X11,
                    reason: "X11 hotkey backend is not started".to_owned(),
                    fallback_instructions: generic_fallback_instructions(
                        Platform::Linux,
                        BackendKind::X11,
                    ),
                });
            };
            native.register(binding)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = binding;
            Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::X11,
                reason: "X11 global hotkey backend is only supported on Linux".to_owned(),
                fallback_instructions: generic_fallback_instructions(
                    Platform::Linux,
                    BackendKind::X11,
                ),
            })
        }
    }

    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        #[cfg(target_os = "linux")]
        {
            if let Some(native) = &self.native {
                native.unregister(id);
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = id;
        }
        Ok(())
    }

    fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        #[cfg(target_os = "linux")]
        {
            if let Some(native) = &self.native {
                return native.active_bindings();
            }
        }
        Vec::new()
    }

    fn binding_problem(&self, id: &str) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            self.native.as_ref()?.binding_problem(id)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = id;
            None
        }
    }

    fn restore_binding(&mut self, id: &str) -> Result<RegisteredShortcut, HotkeyError> {
        #[cfg(target_os = "linux")]
        if let Some(native) = &self.native {
            return native.restore_binding(id);
        }
        Err(HotkeyError::NotRegistered { id: id.to_owned() })
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        #[cfg(target_os = "linux")]
        {
            if let Some(mut native) = self.native.take() {
                native.stop();
            }
        }
        Ok(())
    }
}
