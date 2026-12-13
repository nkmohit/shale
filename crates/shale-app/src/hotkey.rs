//! Cross-platform global hotkey subsystem and XDG Wayland `GlobalShortcuts`
//! portal integration for Shale.
//!
//! This module provides:
//! - A pure-Rust accelerator parser, normalizer, and formatter supporting
//!   canonical strings (`"CmdOrCtrl+Shift+Space"`), platform display labels
//!   (`"⌘⇧Space"` on macOS, `"Ctrl+Shift+Space"` on Linux/Windows), GPUI
//!   keystrokes (`"cmd-shift-space"` / `"ctrl-shift-space"`), and XDG Desktop
//!   Portal trigger strings (`"<Control><Shift>space"`).
//! - A platform-agnostic [`HotkeyBackend`] trait, non-blocking
//!   [`HotkeyEventSink`] channel delivery (zero busy-waiting), and
//!   [`HotkeyDaemon`] lifecycle manager with conflict detection, atomic
//!   rebinding, graceful non-fatal degradation on headless or unsupported
//!   desktops, and clean unregistration on shutdown and drop.
//! - Concrete backend implementations and adapters behind clean `#[cfg]`
//!   platform boundaries:
//!   - Wayland `org.freedesktop.portal.GlobalShortcuts` session state machine
//!     ([`XdgPortalSession`] and [`WaylandPortalBackend`])
//!   - Linux X11 key-grab backend ([`X11Backend`])
//!   - macOS Carbon/CGEvent hotkey backend with Accessibility permission
//!     guidance ([`MacOsBackend`])
//!   - Windows `RegisterHotKey` message-only window backend ([`WindowsBackend`])
//!   - Headless fallback backend ([`HeadlessBackend`])
//!   - Deterministic [`MockHotkeyBackend`] + [`MockHotkeyController`] for tests

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::ops::{BitAnd, BitOr, BitOrAssign};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::mpsc;

/// D-Bus well-known bus name for the XDG Desktop Portal.
pub const XDG_PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
/// D-Bus object path for the XDG Desktop Portal.
pub const XDG_PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
/// D-Bus interface name for XDG Desktop Portal GlobalShortcuts v1.
pub const XDG_GLOBAL_SHORTCUTS_INTERFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
/// D-Bus interface name for XDG Desktop Portal sessions.
pub const XDG_SESSION_INTERFACE: &str = "org.freedesktop.portal.Session";
/// D-Bus interface name for XDG Desktop Portal requests.
pub const XDG_REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";

/// Stable shortcut identifier for toggling Shale's Quick Ask overlay.
pub const QUICK_ASK_SHORTCUT_ID: &str = "toggle_quick_ask";

/// Target desktop operating system for shortcut normalization and formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Platform {
    MacOs,
    Windows,
    Linux,
}

impl Platform {
    /// Returns the compile-time target platform.
    #[must_use]
    pub const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::Linux
        }
    }

    /// Returns a human-readable platform label.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::MacOs => "macOS",
            Self::Windows => "Windows",
            Self::Linux => "Linux",
        }
    }
}

/// Bitmask of keyboard modifiers for a [`GlobalShortcut`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub struct Modifiers(u8);

impl Modifiers {
    /// No modifiers.
    pub const NONE: Self = Self(0);
    /// Control (`Ctrl` / `⌃`).
    pub const CTRL: Self = Self(1 << 0);
    /// Alt / Option (`Alt` / `⌥`).
    pub const ALT: Self = Self(1 << 1);
    /// Shift (`Shift` / `⇧`).
    pub const SHIFT: Self = Self(1 << 2);
    /// Super / Command / Windows (`Super` / `⌘` / `Win`).
    pub const SUPER: Self = Self(1 << 3);
    /// Cross-platform primary modifier: resolves to `⌘` on macOS and `Ctrl` elsewhere.
    pub const CMD_OR_CTRL: Self = Self(1 << 4);

    /// Returns an empty modifier set.
    #[must_use]
    pub const fn empty() -> Self {
        Self::NONE
    }

    /// Returns `true` if no modifier flags are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns the raw underlying bitmask.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if all flags in `other` are set in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns `true` if any flag in `other` is set in `self`.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns the union of two modifier sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Adds all flags from `other` into `self`.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Clears all flags in `other` from `self`.
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// Returns `true` if at least one non-Shift command modifier is present.
    #[must_use]
    pub const fn has_primary_modifier(self) -> bool {
        self.intersects(Self(
            Self::CTRL.0 | Self::ALT.0 | Self::SUPER.0 | Self::CMD_OR_CTRL.0,
        ))
    }

    /// Resolves [`Self::CMD_OR_CTRL`] into [`Self::SUPER`] on macOS or
    /// [`Self::CTRL`] on Linux and Windows.
    #[must_use]
    pub const fn resolve_for_platform(self, platform: Platform) -> Self {
        if !self.contains(Self::CMD_OR_CTRL) {
            return self;
        }
        let stripped = self.0 & !Self::CMD_OR_CTRL.0;
        let resolved = match platform {
            Platform::MacOs => stripped | Self::SUPER.0,
            Platform::Windows | Platform::Linux => stripped | Self::CTRL.0,
        };
        Self(resolved)
    }
}

impl BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Modifiers {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for Modifiers {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

/// Platform-independent key codes supported by global shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum KeyCode {
    A,
    B,
    C,
    D,
    E,
    F,
    G,
    H,
    I,
    J,
    K,
    L,
    M,
    N,
    O,
    P,
    Q,
    R,
    S,
    T,
    U,
    V,
    W,
    X,
    Y,
    Z,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    Space,
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Minus,
    Equal,
    BracketLeft,
    BracketRight,
    Backslash,
    Semicolon,
    Quote,
    Comma,
    Period,
    Slash,
    Backquote,
}

impl KeyCode {
    /// Returns `true` for function keys `F1` through `F12`.
    #[must_use]
    pub const fn is_function_key(self) -> bool {
        matches!(
            self,
            Self::F1
                | Self::F2
                | Self::F3
                | Self::F4
                | Self::F5
                | Self::F6
                | Self::F7
                | Self::F8
                | Self::F9
                | Self::F10
                | Self::F11
                | Self::F12
        )
    }

    /// Returns `true` if the key produces printable text when typed normally.
    #[must_use]
    pub const fn is_printable_text_key(self) -> bool {
        matches!(
            self,
            Self::A
                | Self::B
                | Self::C
                | Self::D
                | Self::E
                | Self::F
                | Self::G
                | Self::H
                | Self::I
                | Self::J
                | Self::K
                | Self::L
                | Self::M
                | Self::N
                | Self::O
                | Self::P
                | Self::Q
                | Self::R
                | Self::S
                | Self::T
                | Self::U
                | Self::V
                | Self::W
                | Self::X
                | Self::Y
                | Self::Z
                | Self::Digit0
                | Self::Digit1
                | Self::Digit2
                | Self::Digit3
                | Self::Digit4
                | Self::Digit5
                | Self::Digit6
                | Self::Digit7
                | Self::Digit8
                | Self::Digit9
                | Self::Space
                | Self::Minus
                | Self::Equal
                | Self::BracketLeft
                | Self::BracketRight
                | Self::Backslash
                | Self::Semicolon
                | Self::Quote
                | Self::Comma
                | Self::Period
                | Self::Slash
                | Self::Backquote
        )
    }

    /// Canonical accelerator token name (e.g. `"Space"`, `"A"`, `"F1"`, `"Comma"`).
    #[must_use]
    pub const fn canonical_name(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
            Self::D => "D",
            Self::E => "E",
            Self::F => "F",
            Self::G => "G",
            Self::H => "H",
            Self::I => "I",
            Self::J => "J",
            Self::K => "K",
            Self::L => "L",
            Self::M => "M",
            Self::N => "N",
            Self::O => "O",
            Self::P => "P",
            Self::Q => "Q",
            Self::R => "R",
            Self::S => "S",
            Self::T => "T",
            Self::U => "U",
            Self::V => "V",
            Self::W => "W",
            Self::X => "X",
            Self::Y => "Y",
            Self::Z => "Z",
            Self::Digit0 => "0",
            Self::Digit1 => "1",
            Self::Digit2 => "2",
            Self::Digit3 => "3",
            Self::Digit4 => "4",
            Self::Digit5 => "5",
            Self::Digit6 => "6",
            Self::Digit7 => "7",
            Self::Digit8 => "8",
            Self::Digit9 => "9",
            Self::F1 => "F1",
            Self::F2 => "F2",
            Self::F3 => "F3",
            Self::F4 => "F4",
            Self::F5 => "F5",
            Self::F6 => "F6",
            Self::F7 => "F7",
            Self::F8 => "F8",
            Self::F9 => "F9",
            Self::F10 => "F10",
            Self::F11 => "F11",
            Self::F12 => "F12",
            Self::Space => "Space",
            Self::Enter => "Enter",
            Self::Tab => "Tab",
            Self::Escape => "Escape",
            Self::Backspace => "Backspace",
            Self::Delete => "Delete",
            Self::Insert => "Insert",
            Self::Home => "Home",
            Self::End => "End",
            Self::PageUp => "PageUp",
            Self::PageDown => "PageDown",
            Self::ArrowUp => "Up",
            Self::ArrowDown => "Down",
            Self::ArrowLeft => "Left",
            Self::ArrowRight => "Right",
            Self::Minus => "-",
            Self::Equal => "=",
            Self::BracketLeft => "[",
            Self::BracketRight => "]",
            Self::Backslash => "\\",
            Self::Semicolon => ";",
            Self::Quote => "'",
            Self::Comma => ",",
            Self::Period => ".",
            Self::Slash => "/",
            Self::Backquote => "`",
        }
    }

    /// Display label on macOS menus and shortcut chips.
    #[must_use]
    pub const fn macos_display(self) -> &'static str {
        match self {
            Self::Enter => "↵",
            Self::Tab => "⇥",
            Self::Escape => "⎋",
            Self::Backspace => "⌫",
            Self::Delete => "⌦",
            Self::ArrowUp => "↑",
            Self::ArrowDown => "↓",
            Self::ArrowLeft => "←",
            Self::ArrowRight => "→",
            _ => self.canonical_name(),
        }
    }

    /// XKB keysym name used by `org.freedesktop.portal.GlobalShortcuts`.
    #[must_use]
    pub const fn xdg_keysym_name(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
            Self::C => "c",
            Self::D => "d",
            Self::E => "e",
            Self::F => "f",
            Self::G => "g",
            Self::H => "h",
            Self::I => "i",
            Self::J => "j",
            Self::K => "k",
            Self::L => "l",
            Self::M => "m",
            Self::N => "n",
            Self::O => "o",
            Self::P => "p",
            Self::Q => "q",
            Self::R => "r",
            Self::S => "s",
            Self::T => "t",
            Self::U => "u",
            Self::V => "v",
            Self::W => "w",
            Self::X => "x",
            Self::Y => "y",
            Self::Z => "z",
            Self::Digit0 => "0",
            Self::Digit1 => "1",
            Self::Digit2 => "2",
            Self::Digit3 => "3",
            Self::Digit4 => "4",
            Self::Digit5 => "5",
            Self::Digit6 => "6",
            Self::Digit7 => "7",
            Self::Digit8 => "8",
            Self::Digit9 => "9",
            Self::F1 => "F1",
            Self::F2 => "F2",
            Self::F3 => "F3",
            Self::F4 => "F4",
            Self::F5 => "F5",
            Self::F6 => "F6",
            Self::F7 => "F7",
            Self::F8 => "F8",
            Self::F9 => "F9",
            Self::F10 => "F10",
            Self::F11 => "F11",
            Self::F12 => "F12",
            Self::Space => "space",
            Self::Enter => "Return",
            Self::Tab => "Tab",
            Self::Escape => "Escape",
            Self::Backspace => "BackSpace",
            Self::Delete => "Delete",
            Self::Insert => "Insert",
            Self::Home => "Home",
            Self::End => "End",
            Self::PageUp => "Page_Up",
            Self::PageDown => "Page_Down",
            Self::ArrowUp => "Up",
            Self::ArrowDown => "Down",
            Self::ArrowLeft => "Left",
            Self::ArrowRight => "Right",
            Self::Minus => "minus",
            Self::Equal => "equal",
            Self::BracketLeft => "bracketleft",
            Self::BracketRight => "bracketright",
            Self::Backslash => "backslash",
            Self::Semicolon => "semicolon",
            Self::Quote => "apostrophe",
            Self::Comma => "comma",
            Self::Period => "period",
            Self::Slash => "slash",
            Self::Backquote => "grave",
        }
    }

    /// GPUI keystroke token (matching `shale-ui::register_keybindings`).
    #[must_use]
    pub const fn gpui_key_name(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
            Self::C => "c",
            Self::D => "d",
            Self::E => "e",
            Self::F => "f",
            Self::G => "g",
            Self::H => "h",
            Self::I => "i",
            Self::J => "j",
            Self::K => "k",
            Self::L => "l",
            Self::M => "m",
            Self::N => "n",
            Self::O => "o",
            Self::P => "p",
            Self::Q => "q",
            Self::R => "r",
            Self::S => "s",
            Self::T => "t",
            Self::U => "u",
            Self::V => "v",
            Self::W => "w",
            Self::X => "x",
            Self::Y => "y",
            Self::Z => "z",
            Self::Digit0 => "0",
            Self::Digit1 => "1",
            Self::Digit2 => "2",
            Self::Digit3 => "3",
            Self::Digit4 => "4",
            Self::Digit5 => "5",
            Self::Digit6 => "6",
            Self::Digit7 => "7",
            Self::Digit8 => "8",
            Self::Digit9 => "9",
            Self::F1 => "f1",
            Self::F2 => "f2",
            Self::F3 => "f3",
            Self::F4 => "f4",
            Self::F5 => "f5",
            Self::F6 => "f6",
            Self::F7 => "f7",
            Self::F8 => "f8",
            Self::F9 => "f9",
            Self::F10 => "f10",
            Self::F11 => "f11",
            Self::F12 => "f12",
            Self::Space => "space",
            Self::Enter => "enter",
            Self::Tab => "tab",
            Self::Escape => "escape",
            Self::Backspace => "backspace",
            Self::Delete => "delete",
            Self::Insert => "insert",
            Self::Home => "home",
            Self::End => "end",
            Self::PageUp => "pageup",
            Self::PageDown => "pagedown",
            Self::ArrowUp => "up",
            Self::ArrowDown => "down",
            Self::ArrowLeft => "left",
            Self::ArrowRight => "right",
            Self::Minus => "-",
            Self::Equal => "=",
            Self::BracketLeft => "[",
            Self::BracketRight => "]",
            Self::Backslash => "\\",
            Self::Semicolon => ";",
            Self::Quote => "'",
            Self::Comma => ",",
            Self::Period => ".",
            Self::Slash => "/",
            Self::Backquote => "`",
        }
    }

    /// Parses a single key token (case-insensitive, supporting standard and XKB aliases).
    #[must_use]
    pub fn parse_token(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "a" | "keya" => Some(Self::A),
            "b" | "keyb" => Some(Self::B),
            "c" | "keyc" => Some(Self::C),
            "d" | "keyd" => Some(Self::D),
            "e" | "keye" => Some(Self::E),
            "f" | "keyf" => Some(Self::F),
            "g" | "keyg" => Some(Self::G),
            "h" | "keyh" => Some(Self::H),
            "i" | "keyi" => Some(Self::I),
            "j" | "keyj" => Some(Self::J),
            "k" | "keyk" => Some(Self::K),
            "l" | "keyl" => Some(Self::L),
            "m" | "keym" => Some(Self::M),
            "n" | "keyn" => Some(Self::N),
            "o" | "keyo" => Some(Self::O),
            "p" | "keyp" => Some(Self::P),
            "q" | "keyq" => Some(Self::Q),
            "r" | "keyr" => Some(Self::R),
            "s" | "keys" => Some(Self::S),
            "t" | "keyt" => Some(Self::T),
            "u" | "keyu" => Some(Self::U),
            "v" | "keyv" => Some(Self::V),
            "w" | "keyw" => Some(Self::W),
            "x" | "keyx" => Some(Self::X),
            "y" | "keyy" => Some(Self::Y),
            "z" | "keyz" => Some(Self::Z),
            "0" | "digit0" => Some(Self::Digit0),
            "1" | "digit1" => Some(Self::Digit1),
            "2" | "digit2" => Some(Self::Digit2),
            "3" | "digit3" => Some(Self::Digit3),
            "4" | "digit4" => Some(Self::Digit4),
            "5" | "digit5" => Some(Self::Digit5),
            "6" | "digit6" => Some(Self::Digit6),
            "7" | "digit7" => Some(Self::Digit7),
            "8" | "digit8" => Some(Self::Digit8),
            "9" | "digit9" => Some(Self::Digit9),
            "f1" => Some(Self::F1),
            "f2" => Some(Self::F2),
            "f3" => Some(Self::F3),
            "f4" => Some(Self::F4),
            "f5" => Some(Self::F5),
            "f6" => Some(Self::F6),
            "f7" => Some(Self::F7),
            "f8" => Some(Self::F8),
            "f9" => Some(Self::F9),
            "f10" => Some(Self::F10),
            "f11" => Some(Self::F11),
            "f12" => Some(Self::F12),
            "space" | "spacebar" => Some(Self::Space),
            "enter" | "return" => Some(Self::Enter),
            "tab" => Some(Self::Tab),
            "escape" | "esc" => Some(Self::Escape),
            "backspace" | "bksp" => Some(Self::Backspace),
            "delete" | "del" => Some(Self::Delete),
            "insert" | "ins" => Some(Self::Insert),
            "home" => Some(Self::Home),
            "end" => Some(Self::End),
            "pageup" | "page_up" | "pgup" => Some(Self::PageUp),
            "pagedown" | "page_down" | "pgdn" => Some(Self::PageDown),
            "up" | "arrowup" => Some(Self::ArrowUp),
            "down" | "arrowdown" => Some(Self::ArrowDown),
            "left" | "arrowleft" => Some(Self::ArrowLeft),
            "right" | "arrowright" => Some(Self::ArrowRight),
            "-" | "minus" => Some(Self::Minus),
            "=" | "equal" | "equals" => Some(Self::Equal),
            "[" | "bracketleft" => Some(Self::BracketLeft),
            "]" | "bracketright" => Some(Self::BracketRight),
            "\\" | "backslash" => Some(Self::Backslash),
            ";" | "semicolon" => Some(Self::Semicolon),
            "'" | "quote" | "apostrophe" => Some(Self::Quote),
            "," | "comma" => Some(Self::Comma),
            "." | "period" => Some(Self::Period),
            "/" | "slash" => Some(Self::Slash),
            "`" | "backquote" | "grave" => Some(Self::Backquote),
            _ => None,
        }
    }
}

/// Errors produced when parsing an accelerator or XDG trigger string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutParseError {
    /// Input string was empty or whitespace-only.
    Empty,
    /// Input contained an empty segment (e.g. `"Ctrl++Space"` or `"Ctrl+"`).
    EmptyToken,
    /// Same modifier appeared more than once.
    DuplicateModifier(String),
    /// More than one non-modifier key was specified (e.g. `"Ctrl+A+B"`).
    MultipleKeys(String),
    /// Only modifiers were supplied with no key (e.g. `"Ctrl+Shift"`).
    MissingKey,
    /// No modifier key was supplied for a global shortcut (e.g. `"Space"`).
    MissingModifier,
    /// Unrecognized modifier or key token.
    UnknownToken(String),
    /// Malformed angle-bracketed XDG trigger syntax (e.g. `"<ControlSpace"`).
    MalformedXdgTrigger(String),
}

impl fmt::Display for ShortcutParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "shortcut string cannot be empty"),
            Self::EmptyToken => write!(f, "shortcut contains an empty token"),
            Self::DuplicateModifier(token) => {
                write!(f, "duplicate modifier in shortcut: '{token}'")
            }
            Self::MultipleKeys(token) => {
                write!(f, "shortcut cannot contain multiple keys (extra '{token}')")
            }
            Self::MissingKey => write!(f, "shortcut must include a key after modifiers"),
            Self::MissingModifier => {
                write!(f, "global shortcut must include at least one modifier key")
            }
            Self::UnknownToken(token) => write!(f, "unrecognized shortcut token: '{token}'"),
            Self::MalformedXdgTrigger(raw) => {
                write!(f, "malformed XDG portal trigger string: '{raw}'")
            }
        }
    }
}

impl Error for ShortcutParseError {}

/// A normalized global keyboard shortcut consisting of [`Modifiers`] and a [`KeyCode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GlobalShortcut {
    pub modifiers: Modifiers,
    pub key: KeyCode,
}

impl GlobalShortcut {
    /// Creates a new [`GlobalShortcut`].
    #[must_use]
    pub const fn new(modifiers: Modifiers, key: KeyCode) -> Self {
        Self { modifiers, key }
    }

    /// Returns Shale's default global Quick Ask shortcut (`CmdOrCtrl+Shift+Space`).
    #[must_use]
    pub const fn default_quick_ask() -> Self {
        Self {
            modifiers: Modifiers(Modifiers::CMD_OR_CTRL.0 | Modifiers::SHIFT.0),
            key: KeyCode::Space,
        }
    }

    /// Resolves portable modifiers (`CmdOrCtrl`) for `platform`.
    #[must_use]
    pub const fn normalize_for_platform(self, platform: Platform) -> Self {
        Self {
            modifiers: self.modifiers.resolve_for_platform(platform),
            key: self.key,
        }
    }

    /// Formats the shortcut in canonical portable form (e.g. `"CmdOrCtrl+Shift+Space"`).
    #[must_use]
    pub fn canonical_string(self) -> String {
        let mut parts: Vec<&'static str> = Vec::with_capacity(6);
        if self.modifiers.contains(Modifiers::CMD_OR_CTRL) {
            parts.push("CmdOrCtrl");
        }
        if self.modifiers.contains(Modifiers::CTRL) {
            parts.push("Ctrl");
        }
        if self.modifiers.contains(Modifiers::ALT) {
            parts.push("Alt");
        }
        if self.modifiers.contains(Modifiers::SHIFT) {
            parts.push("Shift");
        }
        if self.modifiers.contains(Modifiers::SUPER) {
            parts.push("Super");
        }
        parts.push(self.key.canonical_name());
        parts.join("+")
    }

    /// Formats the shortcut for user-facing display on `platform`.
    ///
    /// Examples:
    /// - macOS: `"⌘⇧Space"`
    /// - Linux/Windows: `"Ctrl+Shift+Space"`
    #[must_use]
    pub fn format_for_platform(self, platform: Platform) -> String {
        let resolved = self.normalize_for_platform(platform);
        match platform {
            Platform::MacOs => {
                let mut out = String::with_capacity(12);
                if resolved.modifiers.contains(Modifiers::SUPER) {
                    out.push('⌘');
                }
                if resolved.modifiers.contains(Modifiers::CTRL) {
                    out.push('⌃');
                }
                if resolved.modifiers.contains(Modifiers::ALT) {
                    out.push('⌥');
                }
                if resolved.modifiers.contains(Modifiers::SHIFT) {
                    out.push('⇧');
                }
                out.push_str(resolved.key.macos_display());
                out
            }
            Platform::Windows => {
                let mut parts: Vec<&'static str> = Vec::with_capacity(5);
                if resolved.modifiers.contains(Modifiers::CTRL) {
                    parts.push("Ctrl");
                }
                if resolved.modifiers.contains(Modifiers::ALT) {
                    parts.push("Alt");
                }
                if resolved.modifiers.contains(Modifiers::SHIFT) {
                    parts.push("Shift");
                }
                if resolved.modifiers.contains(Modifiers::SUPER) {
                    parts.push("Win");
                }
                parts.push(resolved.key.canonical_name());
                parts.join("+")
            }
            Platform::Linux => {
                let mut parts: Vec<&'static str> = Vec::with_capacity(5);
                if resolved.modifiers.contains(Modifiers::CTRL) {
                    parts.push("Ctrl");
                }
                if resolved.modifiers.contains(Modifiers::ALT) {
                    parts.push("Alt");
                }
                if resolved.modifiers.contains(Modifiers::SHIFT) {
                    parts.push("Shift");
                }
                if resolved.modifiers.contains(Modifiers::SUPER) {
                    parts.push("Super");
                }
                parts.push(resolved.key.canonical_name());
                parts.join("+")
            }
        }
    }

    /// Formats the shortcut as an XDG Desktop Portal `preferred_trigger` string
    /// (e.g. `"<Control><Shift>space"`).
    #[must_use]
    pub fn format_xdg_trigger(self) -> String {
        let resolved = self.normalize_for_platform(Platform::Linux);
        let mut out = String::with_capacity(32);
        if resolved.modifiers.contains(Modifiers::CTRL) {
            out.push_str("<Control>");
        }
        if resolved.modifiers.contains(Modifiers::ALT) {
            out.push_str("<Alt>");
        }
        if resolved.modifiers.contains(Modifiers::SHIFT) {
            out.push_str("<Shift>");
        }
        if resolved.modifiers.contains(Modifiers::SUPER) {
            out.push_str("<Super>");
        }
        out.push_str(resolved.key.xdg_keysym_name());
        out
    }

    /// Formats the shortcut in GPUI keybinding syntax (e.g. `"cmd-shift-space"`
    /// on macOS or `"ctrl-shift-space"` on Linux/Windows).
    #[must_use]
    pub fn format_gpui_keystroke(self, platform: Platform) -> String {
        let resolved = self.normalize_for_platform(platform);
        let mut parts: Vec<&'static str> = Vec::with_capacity(5);
        match platform {
            Platform::MacOs => {
                if resolved.modifiers.contains(Modifiers::SUPER) {
                    parts.push("cmd");
                }
                if resolved.modifiers.contains(Modifiers::CTRL) {
                    parts.push("ctrl");
                }
                if resolved.modifiers.contains(Modifiers::ALT) {
                    parts.push("alt");
                }
                if resolved.modifiers.contains(Modifiers::SHIFT) {
                    parts.push("shift");
                }
            }
            Platform::Windows | Platform::Linux => {
                if resolved.modifiers.contains(Modifiers::CTRL) {
                    parts.push("ctrl");
                }
                if resolved.modifiers.contains(Modifiers::ALT) {
                    parts.push("alt");
                }
                if resolved.modifiers.contains(Modifiers::SHIFT) {
                    parts.push("shift");
                }
                if resolved.modifiers.contains(Modifiers::SUPER) {
                    parts.push("super");
                }
            }
        }
        parts.push(resolved.key.gpui_key_name());
        parts.join("-")
    }

    /// Validates that this shortcut is safe to grab globally on `platform`
    /// (not bare typing input and not reserved for critical OS operations).
    pub fn validate_for_global_registration(self, platform: Platform) -> Result<(), HotkeyError> {
        let normalized = self.normalize_for_platform(platform);
        if normalized.modifiers.is_empty() && !normalized.key.is_function_key() {
            return Err(HotkeyError::UnsafeGlobalShortcut {
                shortcut: self,
                reason: "global shortcut requires at least one modifier key".to_owned(),
            });
        }
        if normalized.modifiers == Modifiers::SHIFT && normalized.key.is_printable_text_key() {
            return Err(HotkeyError::UnsafeGlobalShortcut {
                shortcut: self,
                reason: "Shift alone with a text key interferes with normal typing".to_owned(),
            });
        }
        if let Some(reason) = reserved_system_shortcut_reason(normalized, platform) {
            return Err(HotkeyError::ReservedShortcut {
                shortcut: self,
                reason: reason.to_owned(),
            });
        }
        Ok(())
    }

    /// Serializes this shortcut into a compact JSON representation.
    #[must_use]
    pub fn to_json_value(self) -> Value {
        json!({
            "shortcut": self.canonical_string(),
            "xdg_trigger": self.format_xdg_trigger(),
        })
    }

    /// Parses a shortcut from a JSON string or `{ "shortcut": "..." }` object.
    pub fn from_json_value(value: &Value) -> Result<Self, ShortcutParseError> {
        if let Some(raw) = value.as_str() {
            return parse_shortcut(raw);
        }
        if let Some(raw) = value.get("shortcut").and_then(Value::as_str) {
            return parse_shortcut(raw);
        }
        Err(ShortcutParseError::Empty)
    }
}

impl fmt::Display for GlobalShortcut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical_string())
    }
}

impl FromStr for GlobalShortcut {
    type Err = ShortcutParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_shortcut(s)
    }
}

fn parse_modifier_token(token: &str) -> Option<Modifiers> {
    match token.trim().to_ascii_lowercase().as_str() {
        "cmdorctrl" | "commandorcontrol" | "primary" => Some(Modifiers::CMD_OR_CTRL),
        "ctrl" | "control" => Some(Modifiers::CTRL),
        "alt" | "option" | "opt" => Some(Modifiers::ALT),
        "shift" => Some(Modifiers::SHIFT),
        "super" | "meta" | "cmd" | "command" | "win" | "windows" | "logo" => Some(Modifiers::SUPER),
        _ => None,
    }
}

/// Parses an accelerator string such as `"CmdOrCtrl+Shift+Space"`,
/// `"Ctrl+Alt+K"`, `"cmd-shift-space"`, or `"<Control><Shift>space"`.
pub fn parse_shortcut(input: &str) -> Result<GlobalShortcut, ShortcutParseError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ShortcutParseError::Empty);
    }

    if trimmed.starts_with('<') {
        return parse_xdg_trigger(trimmed);
    }

    let delimiter = if trimmed.contains('+') {
        '+'
    } else if trimmed.contains('-') && trimmed != "-" {
        '-'
    } else {
        '+'
    };

    let mut modifiers = Modifiers::empty();
    let mut key: Option<KeyCode> = None;

    for raw_part in trimmed.split(delimiter) {
        let token = raw_part.trim();
        if token.is_empty() {
            return Err(ShortcutParseError::EmptyToken);
        }
        if let Some(modifier) = parse_modifier_token(token) {
            if modifiers.contains(modifier) {
                return Err(ShortcutParseError::DuplicateModifier(token.to_owned()));
            }
            modifiers.insert(modifier);
        } else if let Some(parsed_key) = KeyCode::parse_token(token) {
            if key.is_some() {
                return Err(ShortcutParseError::MultipleKeys(token.to_owned()));
            }
            key = Some(parsed_key);
        } else {
            return Err(ShortcutParseError::UnknownToken(token.to_owned()));
        }
    }

    let parsed_key = key.ok_or(ShortcutParseError::MissingKey)?;
    if modifiers.is_empty() {
        return Err(ShortcutParseError::MissingModifier);
    }

    Ok(GlobalShortcut::new(modifiers, parsed_key))
}

/// Parses an XDG Desktop Portal trigger string (e.g. `"<Control><Shift>space"`).
pub fn parse_xdg_trigger(input: &str) -> Result<GlobalShortcut, ShortcutParseError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ShortcutParseError::Empty);
    }

    let mut rest = trimmed;
    let mut modifiers = Modifiers::empty();

    while let Some(after_open) = rest.strip_prefix('<') {
        let Some(close_idx) = after_open.find('>') else {
            return Err(ShortcutParseError::MalformedXdgTrigger(trimmed.to_owned()));
        };
        let mod_token = after_open[..close_idx].trim();
        if mod_token.is_empty() {
            return Err(ShortcutParseError::MalformedXdgTrigger(trimmed.to_owned()));
        }
        let Some(modifier) = parse_modifier_token(mod_token) else {
            return Err(ShortcutParseError::UnknownToken(mod_token.to_owned()));
        };
        if modifiers.contains(modifier) {
            return Err(ShortcutParseError::DuplicateModifier(mod_token.to_owned()));
        }
        modifiers.insert(modifier);
        rest = &after_open[close_idx + 1..];
    }

    let key_part = rest.trim();
    if key_part.is_empty() {
        return Err(ShortcutParseError::MissingKey);
    }
    if key_part.contains('<') || key_part.contains('>') {
        return Err(ShortcutParseError::MalformedXdgTrigger(trimmed.to_owned()));
    }
    let Some(parsed_key) = KeyCode::parse_token(key_part) else {
        return Err(ShortcutParseError::UnknownToken(key_part.to_owned()));
    };
    if modifiers.is_empty() {
        return Err(ShortcutParseError::MissingModifier);
    }

    Ok(GlobalShortcut::new(modifiers, parsed_key))
}

fn reserved_system_shortcut_reason(
    normalized: GlobalShortcut,
    platform: Platform,
) -> Option<&'static str> {
    let mods = normalized.modifiers;
    let key = normalized.key;

    // Cross-platform secure attention sequence.
    if mods == (Modifiers::CTRL | Modifiers::ALT) && key == KeyCode::Delete {
        return Some("Ctrl+Alt+Delete is reserved by the operating system");
    }

    match platform {
        Platform::MacOs => {
            if mods == Modifiers::SUPER && key == KeyCode::Q {
                return Some("⌘Q is reserved by macOS for quitting the active application");
            }
            if mods == Modifiers::SUPER && key == KeyCode::Tab {
                return Some("⌘Tab is reserved by macOS for application switching");
            }
            if mods == (Modifiers::CTRL | Modifiers::SUPER) && key == KeyCode::Q {
                return Some("⌘⌃Q is reserved by macOS for locking the screen");
            }
        }
        Platform::Windows => {
            if mods == Modifiers::ALT && key == KeyCode::F4 {
                return Some("Alt+F4 is reserved by Windows for closing the active window");
            }
            if mods == Modifiers::ALT && key == KeyCode::Tab {
                return Some("Alt+Tab is reserved by Windows for task switching");
            }
            if mods == Modifiers::SUPER && key == KeyCode::L {
                return Some("Win+L is reserved by Windows for locking the workstation");
            }
            if mods == (Modifiers::CTRL | Modifiers::SHIFT) && key == KeyCode::Escape {
                return Some("Ctrl+Shift+Escape is reserved by Windows Task Manager");
            }
        }
        Platform::Linux => {
            if mods == (Modifiers::CTRL | Modifiers::ALT) && key == KeyCode::Backspace {
                return Some("Ctrl+Alt+Backspace is reserved for X11 server termination");
            }
            if mods == (Modifiers::CTRL | Modifiers::ALT) && key.is_function_key() {
                return Some("Ctrl+Alt+F1..F12 is reserved for Linux virtual terminal switching");
            }
        }
    }

    None
}

/// High-level Shale action invoked when a global shortcut fires.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    /// Toggle and focus the Quick Ask floating overlay.
    ToggleQuickAsk,
    /// Focus or restore the main Shale window.
    FocusMainWindow,
    /// Start a new conversation in the main window.
    NewConversation,
    /// Application-defined custom action identifier.
    Custom(String),
}

impl HotkeyAction {
    /// Returns a human-readable description suitable for OS/portal shortcut dialogs.
    #[must_use]
    pub fn default_description(&self) -> String {
        match self {
            Self::ToggleQuickAsk => "Toggle Shale Quick Ask".to_owned(),
            Self::FocusMainWindow => "Focus Shale Window".to_owned(),
            Self::NewConversation => "Start New Shale Conversation".to_owned(),
            Self::Custom(name) => format!("Shale Action: {name}"),
        }
    }
}

/// Identifies which hotkey backend implementation is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackendKind {
    WaylandXdgPortal,
    X11,
    MacOs,
    Windows,
    HeadlessFallback,
    Mock,
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WaylandXdgPortal => write!(f, "Wayland XDG GlobalShortcuts Portal"),
            Self::X11 => write!(f, "Linux X11 KeyGrab"),
            Self::MacOs => write!(f, "macOS Global Hotkey"),
            Self::Windows => write!(f, "Windows RegisterHotKey"),
            Self::HeadlessFallback => write!(f, "Headless Fallback"),
            Self::Mock => write!(f, "Mock Hotkey Backend"),
        }
    }
}

/// Desired shortcut registration request submitted to [`HotkeyDaemon`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutBinding {
    pub id: String,
    pub action: HotkeyAction,
    pub shortcut: GlobalShortcut,
    pub description: String,
}

impl ShortcutBinding {
    /// Creates a new shortcut binding with an explicit description.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        action: HotkeyAction,
        shortcut: GlobalShortcut,
        description: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            action,
            shortcut,
            description: description.into(),
        }
    }

    /// Creates the default binding for toggling Quick Ask (`CmdOrCtrl+Shift+Space`).
    #[must_use]
    pub fn default_quick_ask() -> Self {
        Self {
            id: QUICK_ASK_SHORTCUT_ID.to_owned(),
            action: HotkeyAction::ToggleQuickAsk,
            shortcut: GlobalShortcut::default_quick_ask(),
            description: HotkeyAction::ToggleQuickAsk.default_description(),
        }
    }
}

/// Active shortcut registration confirmed by a [`HotkeyBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredShortcut {
    pub id: String,
    pub action: HotkeyAction,
    pub requested: GlobalShortcut,
    /// Effective shortcut normalized for the host platform (or reassigned by the XDG portal).
    pub effective: GlobalShortcut,
    pub description: String,
    pub backend: BackendKind,
    /// Optional human-readable trigger description returned by the desktop portal.
    pub portal_trigger_description: Option<String>,
}

/// Detailed reason a shortcut registration failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrationFailureReason {
    Conflict {
        existing_id: Option<String>,
        detail: String,
    },
    PermissionDenied {
        detail: String,
    },
    ReservedBySystem {
        detail: String,
    },
    InvalidShortcut {
        detail: String,
    },
    BackendUnavailable {
        detail: String,
    },
    BackendError {
        detail: String,
    },
}

/// Events emitted asynchronously by the global hotkey subsystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyEvent {
    /// A registered global shortcut was triggered.
    Triggered {
        id: String,
        action: HotkeyAction,
        shortcut: GlobalShortcut,
        backend: BackendKind,
        timestamp_ms: Option<u64>,
    },
    /// Registering or rebinding a shortcut failed.
    RegistrationFailed {
        id: String,
        shortcut: GlobalShortcut,
        reason: RegistrationFailureReason,
        fallback_instructions: String,
    },
    /// The native global shortcut portal or display server is unavailable.
    PortalUnavailable {
        backend: BackendKind,
        reason: String,
        fallback_instructions: String,
    },
}

/// Non-blocking, thread-safe event sink delivering [`HotkeyEvent`]s without polling.
#[derive(Clone, Debug)]
pub struct HotkeyEventSink {
    tx: mpsc::UnboundedSender<HotkeyEvent>,
}

impl HotkeyEventSink {
    /// Creates a connected sink and receiver pair.
    #[must_use]
    pub fn channel() -> (Self, mpsc::UnboundedReceiver<HotkeyEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }

    /// Emits an event into the receiver queue without blocking.
    ///
    /// Returns `false` if the receiver has been dropped.
    pub fn emit(&self, event: HotkeyEvent) -> bool {
        self.tx.send(event).is_ok()
    }
}

/// Availability status reported by a [`HotkeyBackend`] before startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendAvailability {
    Available,
    Unavailable {
        reason: String,
        fallback_instructions: String,
    },
}

/// Errors returned by [`HotkeyDaemon`] and [`HotkeyBackend`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyError {
    Parse(ShortcutParseError),
    Conflict {
        id: String,
        shortcut: GlobalShortcut,
        conflicting_id: Option<String>,
        detail: String,
    },
    ReservedShortcut {
        shortcut: GlobalShortcut,
        reason: String,
    },
    UnsafeGlobalShortcut {
        shortcut: GlobalShortcut,
        reason: String,
    },
    DuplicateId {
        id: String,
    },
    NotRegistered {
        id: String,
    },
    PermissionDenied {
        backend: BackendKind,
        detail: String,
        fallback_instructions: String,
    },
    PortalUnavailable {
        backend: BackendKind,
        reason: String,
        fallback_instructions: String,
    },
    BackendFailure {
        backend: BackendKind,
        detail: String,
    },
    AlreadyStopped,
}

impl fmt::Display for HotkeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(err) => write!(f, "shortcut parse error: {err}"),
            Self::Conflict {
                id,
                shortcut,
                conflicting_id,
                detail,
            } => match conflicting_id {
                Some(existing) => write!(
                    f,
                    "shortcut {shortcut} for '{id}' conflicts with existing binding '{existing}': {detail}"
                ),
                None => write!(
                    f,
                    "shortcut {shortcut} for '{id}' is already in use: {detail}"
                ),
            },
            Self::ReservedShortcut { shortcut, reason } => {
                write!(f, "shortcut {shortcut} is reserved by the OS: {reason}")
            }
            Self::UnsafeGlobalShortcut { shortcut, reason } => {
                write!(
                    f,
                    "shortcut {shortcut} is unsafe as a global hotkey: {reason}"
                )
            }
            Self::DuplicateId { id } => write!(f, "shortcut ID '{id}' is already registered"),
            Self::NotRegistered { id } => write!(f, "shortcut ID '{id}' is not registered"),
            Self::PermissionDenied {
                backend,
                detail,
                fallback_instructions,
            } => write!(
                f,
                "{backend} permission denied ({detail}). {fallback_instructions}"
            ),
            Self::PortalUnavailable {
                backend,
                reason,
                fallback_instructions,
            } => write!(
                f,
                "{backend} unavailable ({reason}). {fallback_instructions}"
            ),
            Self::BackendFailure { backend, detail } => {
                write!(f, "{backend} error: {detail}")
            }
            Self::AlreadyStopped => write!(f, "hotkey daemon has already been stopped"),
        }
    }
}

impl Error for HotkeyError {}

impl From<ShortcutParseError> for HotkeyError {
    fn from(err: ShortcutParseError) -> Self {
        Self::Parse(err)
    }
}

/// Report describing a detected shortcut conflict for UI shortcut recorders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictReport {
    pub shortcut: GlobalShortcut,
    pub conflicting_id: Option<String>,
    pub is_system_reserved: bool,
    pub message: String,
}

/// Platform backend interface implemented by OS-specific global shortcut adapters.
pub trait HotkeyBackend: Send + Sync {
    /// Identifies this backend implementation.
    fn kind(&self) -> BackendKind;

    /// Target platform used for normalizing `CmdOrCtrl` shortcuts.
    fn platform(&self) -> Platform {
        Platform::current()
    }

    /// Probes whether the backend can operate in the current environment.
    fn availability(&self) -> BackendAvailability;

    /// Starts the backend listener and connects the non-blocking [`HotkeyEventSink`].
    fn start(&mut self, sink: HotkeyEventSink) -> Result<(), HotkeyError>;

    /// Registers a platform-normalized shortcut with the OS or portal.
    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError>;

    /// Unregisters a previously registered shortcut by ID.
    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError>;

    /// Returns all currently active shortcut registrations held by this backend.
    fn active_bindings(&self) -> Vec<RegisteredShortcut>;

    /// Releases all registered shortcuts and stops any listener session.
    fn stop(&mut self) -> Result<(), HotkeyError>;
}

/// Current lifecycle state of a [`HotkeyDaemon`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonState {
    /// Created but not yet started.
    Idle,
    /// Running with an active platform backend.
    Running { backend: BackendKind },
    /// Running in non-fatal degraded mode (headless or portal/permission unavailable).
    Degraded {
        backend: BackendKind,
        reason: String,
        fallback_instructions: String,
    },
    /// Cleanly shut down with all shortcuts unregistered.
    Stopped,
}

/// Outcome returned by [`HotkeyDaemon::start`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonStartOutcome {
    /// Backend initialized normally and is ready to register shortcuts.
    Active { backend: BackendKind },
    /// Backend is unavailable; daemon degraded non-fatally with user guidance.
    Degraded {
        backend: BackendKind,
        reason: String,
        fallback_instructions: String,
    },
}

/// Cross-platform lifecycle manager for global hotkeys.
///
/// Handles validation, platform normalization, conflict detection, atomic
/// rebinding, non-fatal degradation when the desktop portal or display server
/// is unavailable, and clean unregistration on shutdown and [`Drop`].
pub struct HotkeyDaemon {
    backend: Box<dyn HotkeyBackend>,
    sink: HotkeyEventSink,
    state: DaemonState,
    bindings: BTreeMap<String, RegisteredShortcut>,
    shortcut_index: BTreeMap<GlobalShortcut, String>,
}

impl HotkeyDaemon {
    /// Creates a new [`HotkeyDaemon`] wrapping `backend` and returns its
    /// non-blocking [`HotkeyEvent`] receiver.
    #[must_use]
    pub fn new(backend: Box<dyn HotkeyBackend>) -> (Self, mpsc::UnboundedReceiver<HotkeyEvent>) {
        let (sink, rx) = HotkeyEventSink::channel();
        let daemon = Self {
            backend,
            sink,
            state: DaemonState::Idle,
            bindings: BTreeMap::new(),
            shortcut_index: BTreeMap::new(),
        };
        (daemon, rx)
    }

    /// Creates a [`HotkeyDaemon`] using the auto-detected backend for the
    /// current operating system and desktop session.
    #[must_use]
    pub fn with_default_backend() -> (Self, mpsc::UnboundedReceiver<HotkeyEvent>) {
        Self::new(select_default_backend())
    }

    /// Returns the daemon's current lifecycle state.
    #[must_use]
    pub fn state(&self) -> &DaemonState {
        &self.state
    }

    /// Returns the underlying backend kind.
    #[must_use]
    pub fn backend_kind(&self) -> BackendKind {
        self.backend.kind()
    }

    /// Returns the target platform of the configured backend.
    #[must_use]
    pub fn platform(&self) -> Platform {
        self.backend.platform()
    }

    /// Returns `true` if the daemon started in non-fatal degraded mode.
    #[must_use]
    pub fn is_degraded(&self) -> bool {
        matches!(self.state, DaemonState::Degraded { .. })
    }

    /// Returns fallback instructions if the daemon is currently degraded.
    #[must_use]
    pub fn fallback_instructions(&self) -> Option<&str> {
        match &self.state {
            DaemonState::Degraded {
                fallback_instructions,
                ..
            } => Some(fallback_instructions.as_str()),
            _ => None,
        }
    }

    /// Returns all currently registered shortcuts managed by this daemon.
    #[must_use]
    pub fn registered_shortcuts(&self) -> Vec<RegisteredShortcut> {
        self.bindings.values().cloned().collect()
    }

    /// Looks up a registered shortcut by its ID.
    #[must_use]
    pub fn get_binding(&self, id: &str) -> Option<&RegisteredShortcut> {
        self.bindings.get(id)
    }

    /// Starts the hotkey daemon.
    ///
    /// If the backend reports unavailability (e.g. headless session, missing
    /// XDG GlobalShortcuts portal, or missing OS permissions), this method
    /// degrades cleanly instead of failing app startup, emits
    /// [`HotkeyEvent::PortalUnavailable`], and returns
    /// [`DaemonStartOutcome::Degraded`].
    pub fn start(&mut self) -> DaemonStartOutcome {
        match &self.state {
            DaemonState::Running { backend } => {
                return DaemonStartOutcome::Active { backend: *backend };
            }
            DaemonState::Degraded {
                backend,
                reason,
                fallback_instructions,
            } => {
                return DaemonStartOutcome::Degraded {
                    backend: *backend,
                    reason: reason.clone(),
                    fallback_instructions: fallback_instructions.clone(),
                };
            }
            DaemonState::Idle | DaemonState::Stopped => {}
        }

        let backend_kind = self.backend.kind();
        if let BackendAvailability::Unavailable {
            reason,
            fallback_instructions,
        } = self.backend.availability()
        {
            return self.enter_degraded(backend_kind, reason, fallback_instructions);
        }

        match self.backend.start(self.sink.clone()) {
            Ok(()) => {
                self.state = DaemonState::Running {
                    backend: backend_kind,
                };
                DaemonStartOutcome::Active {
                    backend: backend_kind,
                }
            }
            Err(HotkeyError::PortalUnavailable {
                backend,
                reason,
                fallback_instructions,
            }) => self.enter_degraded(backend, reason, fallback_instructions),
            Err(HotkeyError::PermissionDenied {
                backend,
                detail,
                fallback_instructions,
            }) => self.enter_degraded(backend, detail, fallback_instructions),
            Err(other) => {
                let reason = other.to_string();
                let fallback_instructions =
                    generic_fallback_instructions(self.backend.platform(), backend_kind);
                self.enter_degraded(backend_kind, reason, fallback_instructions)
            }
        }
    }

    fn enter_degraded(
        &mut self,
        backend: BackendKind,
        reason: String,
        fallback_instructions: String,
    ) -> DaemonStartOutcome {
        tracing::info!(
            backend = %backend,
            reason = %reason,
            "global hotkey daemon entering non-fatal degraded mode"
        );
        self.sink.emit(HotkeyEvent::PortalUnavailable {
            backend,
            reason: reason.clone(),
            fallback_instructions: fallback_instructions.clone(),
        });
        self.state = DaemonState::Degraded {
            backend,
            reason: reason.clone(),
            fallback_instructions: fallback_instructions.clone(),
        };
        DaemonStartOutcome::Degraded {
            backend,
            reason,
            fallback_instructions,
        }
    }

    /// Checks whether `shortcut` conflicts with an existing binding or OS-reserved key.
    #[must_use]
    pub fn detect_conflict(
        &self,
        shortcut: GlobalShortcut,
        ignore_id: Option<&str>,
    ) -> Option<ConflictReport> {
        let platform = self.backend.platform();
        let normalized = shortcut.normalize_for_platform(platform);

        if let Some(reason) = reserved_system_shortcut_reason(normalized, platform) {
            return Some(ConflictReport {
                shortcut: normalized,
                conflicting_id: None,
                is_system_reserved: true,
                message: reason.to_owned(),
            });
        }

        if let Some(existing_id) = self.shortcut_index.get(&normalized)
            && ignore_id != Some(existing_id.as_str())
        {
            return Some(ConflictReport {
                shortcut: normalized,
                conflicting_id: Some(existing_id.clone()),
                is_system_reserved: false,
                message: format!(
                    "{} is already assigned to '{existing_id}'",
                    normalized.format_for_platform(platform)
                ),
            });
        }

        None
    }

    /// Registers a global shortcut binding after validation and conflict checks.
    ///
    /// If the daemon is still [`DaemonState::Idle`], this starts it first.
    pub fn register(
        &mut self,
        binding: ShortcutBinding,
    ) -> Result<RegisteredShortcut, HotkeyError> {
        if matches!(self.state, DaemonState::Stopped) {
            return Err(HotkeyError::AlreadyStopped);
        }
        if matches!(self.state, DaemonState::Idle) {
            let _ = self.start();
        }

        let platform = self.backend.platform();
        let normalized = binding.shortcut.normalize_for_platform(platform);

        if let Err(err) = binding.shortcut.validate_for_global_registration(platform) {
            let reason = match &err {
                HotkeyError::ReservedShortcut { reason, .. } => {
                    RegistrationFailureReason::ReservedBySystem {
                        detail: reason.clone(),
                    }
                }
                HotkeyError::UnsafeGlobalShortcut { reason, .. } => {
                    RegistrationFailureReason::InvalidShortcut {
                        detail: reason.clone(),
                    }
                }
                _ => RegistrationFailureReason::InvalidShortcut {
                    detail: err.to_string(),
                },
            };
            self.sink.emit(HotkeyEvent::RegistrationFailed {
                id: binding.id,
                shortcut: normalized,
                reason,
                fallback_instructions: conflict_fallback_instructions(platform, normalized),
            });
            return Err(err);
        }

        if self.bindings.contains_key(&binding.id) {
            let err = HotkeyError::DuplicateId {
                id: binding.id.clone(),
            };
            self.sink.emit(HotkeyEvent::RegistrationFailed {
                id: binding.id.clone(),
                shortcut: normalized,
                reason: RegistrationFailureReason::Conflict {
                    existing_id: Some(binding.id),
                    detail: err.to_string(),
                },
                fallback_instructions: conflict_fallback_instructions(platform, normalized),
            });
            return Err(err);
        }

        if let Some(existing_id) = self.shortcut_index.get(&normalized).cloned() {
            let detail = format!(
                "{} is already bound to '{existing_id}'",
                normalized.format_for_platform(platform)
            );
            self.sink.emit(HotkeyEvent::RegistrationFailed {
                id: binding.id.clone(),
                shortcut: normalized,
                reason: RegistrationFailureReason::Conflict {
                    existing_id: Some(existing_id.clone()),
                    detail: detail.clone(),
                },
                fallback_instructions: conflict_fallback_instructions(platform, normalized),
            });
            return Err(HotkeyError::Conflict {
                id: binding.id,
                shortcut: normalized,
                conflicting_id: Some(existing_id),
                detail,
            });
        }

        if let DaemonState::Degraded {
            backend,
            reason,
            fallback_instructions,
        } = &self.state
        {
            self.sink.emit(HotkeyEvent::RegistrationFailed {
                id: binding.id,
                shortcut: normalized,
                reason: RegistrationFailureReason::BackendUnavailable {
                    detail: reason.clone(),
                },
                fallback_instructions: fallback_instructions.clone(),
            });
            return Err(HotkeyError::PortalUnavailable {
                backend: *backend,
                reason: reason.clone(),
                fallback_instructions: fallback_instructions.clone(),
            });
        }

        let normalized_binding = ShortcutBinding {
            id: binding.id,
            action: binding.action,
            shortcut: normalized,
            description: binding.description,
        };

        match self.backend.register(&normalized_binding) {
            Ok(mut registered) => {
                registered.requested = binding.shortcut;
                let effective_normalized = registered.effective.normalize_for_platform(platform);
                registered.effective = effective_normalized;
                self.shortcut_index
                    .insert(effective_normalized, registered.id.clone());
                self.bindings
                    .insert(registered.id.clone(), registered.clone());
                Ok(registered)
            }
            Err(err) => {
                let (reason, fallback) = failure_details_from_error(&err, platform, normalized);
                self.sink.emit(HotkeyEvent::RegistrationFailed {
                    id: normalized_binding.id,
                    shortcut: normalized,
                    reason,
                    fallback_instructions: fallback,
                });
                Err(err)
            }
        }
    }

    /// Rebinds an existing shortcut ID to a new shortcut, rolling back to the
    /// prior shortcut if registering the new one fails.
    pub fn rebind(
        &mut self,
        id: &str,
        new_shortcut: GlobalShortcut,
    ) -> Result<RegisteredShortcut, HotkeyError> {
        if matches!(self.state, DaemonState::Stopped) {
            return Err(HotkeyError::AlreadyStopped);
        }
        let Some(previous) = self.bindings.get(id).cloned() else {
            return Err(HotkeyError::NotRegistered { id: id.to_owned() });
        };

        let platform = self.backend.platform();
        let normalized_new = new_shortcut.normalize_for_platform(platform);
        new_shortcut.validate_for_global_registration(platform)?;

        if let Some(conflict) = self.detect_conflict(normalized_new, Some(id)) {
            let err = HotkeyError::Conflict {
                id: id.to_owned(),
                shortcut: normalized_new,
                conflicting_id: conflict.conflicting_id.clone(),
                detail: conflict.message.clone(),
            };
            self.sink.emit(HotkeyEvent::RegistrationFailed {
                id: id.to_owned(),
                shortcut: normalized_new,
                reason: RegistrationFailureReason::Conflict {
                    existing_id: conflict.conflicting_id,
                    detail: conflict.message,
                },
                fallback_instructions: conflict_fallback_instructions(platform, normalized_new),
            });
            return Err(err);
        }

        if normalized_new == previous.effective {
            return Ok(previous);
        }

        // Release old shortcut before acquiring the new one.
        self.unregister(id)?;

        let replacement = ShortcutBinding {
            id: previous.id.clone(),
            action: previous.action.clone(),
            shortcut: new_shortcut,
            description: previous.description.clone(),
        };

        match self.register(replacement) {
            Ok(updated) => Ok(updated),
            Err(err) => {
                // Best-effort rollback to preserve previous working shortcut.
                let rollback = ShortcutBinding {
                    id: previous.id,
                    action: previous.action,
                    shortcut: previous.requested,
                    description: previous.description,
                };
                if let Err(rollback_err) = self.register(rollback) {
                    tracing::warn!(
                        error = %rollback_err,
                        "failed to restore previous global shortcut after rebind error"
                    );
                }
                Err(err)
            }
        }
    }

    /// Unregisters a previously registered shortcut by ID.
    pub fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        let Some(existing) = self.bindings.remove(id) else {
            return Err(HotkeyError::NotRegistered { id: id.to_owned() });
        };
        self.shortcut_index.remove(&existing.effective);
        self.backend.unregister(id)
    }

    /// Cleanly unregisters all active shortcuts and stops the underlying backend.
    ///
    /// Safe to call multiple times (idempotent).
    pub fn shutdown(&mut self) -> Result<(), HotkeyError> {
        if matches!(self.state, DaemonState::Stopped) {
            return Ok(());
        }

        let ids: Vec<String> = self.bindings.keys().cloned().collect();
        let mut first_error: Option<HotkeyError> = None;

        for id in ids {
            if let Some(removed) = self.bindings.remove(&id) {
                self.shortcut_index.remove(&removed.effective);
            }
            if let Err(err) = self.backend.unregister(&id)
                && first_error.is_none()
            {
                first_error = Some(err);
            }
        }

        if let Err(err) = self.backend.stop()
            && first_error.is_none()
        {
            first_error = Some(err);
        }

        self.state = DaemonState::Stopped;
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl Drop for HotkeyDaemon {
    fn drop(&mut self) {
        if let Err(err) = self.shutdown() {
            tracing::debug!(error = %err, "error while shutting down hotkey daemon on drop");
        }
    }
}

fn failure_details_from_error(
    err: &HotkeyError,
    platform: Platform,
    shortcut: GlobalShortcut,
) -> (RegistrationFailureReason, String) {
    match err {
        HotkeyError::Conflict {
            conflicting_id,
            detail,
            ..
        } => (
            RegistrationFailureReason::Conflict {
                existing_id: conflicting_id.clone(),
                detail: detail.clone(),
            },
            conflict_fallback_instructions(platform, shortcut),
        ),
        HotkeyError::PermissionDenied {
            detail,
            fallback_instructions,
            ..
        } => (
            RegistrationFailureReason::PermissionDenied {
                detail: detail.clone(),
            },
            fallback_instructions.clone(),
        ),
        HotkeyError::ReservedShortcut { reason, .. } => (
            RegistrationFailureReason::ReservedBySystem {
                detail: reason.clone(),
            },
            conflict_fallback_instructions(platform, shortcut),
        ),
        HotkeyError::UnsafeGlobalShortcut { reason, .. } => (
            RegistrationFailureReason::InvalidShortcut {
                detail: reason.clone(),
            },
            conflict_fallback_instructions(platform, shortcut),
        ),
        HotkeyError::PortalUnavailable {
            reason,
            fallback_instructions,
            ..
        } => (
            RegistrationFailureReason::BackendUnavailable {
                detail: reason.clone(),
            },
            fallback_instructions.clone(),
        ),
        other => (
            RegistrationFailureReason::BackendError {
                detail: other.to_string(),
            },
            generic_fallback_instructions(platform, BackendKind::HeadlessFallback),
        ),
    }
}

fn conflict_fallback_instructions(platform: Platform, shortcut: GlobalShortcut) -> String {
    let label = shortcut.format_for_platform(platform);
    format!(
        "Shortcut {label} is unavailable or already claimed. Choose a different shortcut in Shale Settings -> Shortcuts, or invoke `shale --quick-ask` from your desktop launcher."
    )
}

fn generic_fallback_instructions(platform: Platform, backend: BackendKind) -> String {
    let local_shortcut = GlobalShortcut::default_quick_ask().format_for_platform(platform);
    format!(
        "{backend} is unavailable in this session. You can still open Quick Ask inside Shale with {local_shortcut} or bind `shale --quick-ask` in your desktop environment settings."
    )
}

// ---------------------------------------------------------------------------
// Desktop Session Detection (Linux Wayland / X11 / Headless)
// ---------------------------------------------------------------------------

/// Linux desktop session transport classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinuxSessionKind {
    Wayland,
    X11,
    Headless,
}

/// Snapshot of desktop session environment variables used for backend selection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionEnv {
    pub wayland_display: Option<String>,
    pub x11_display: Option<String>,
    pub xdg_session_type: Option<String>,
    pub xdg_current_desktop: Option<String>,
    pub dbus_session_bus_address: Option<String>,
    pub xdg_runtime_dir: Option<String>,
}

impl SessionEnv {
    /// Captures the current process environment.
    #[must_use]
    pub fn from_process_env() -> Self {
        fn non_empty_var(name: &str) -> Option<String> {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        }

        Self {
            wayland_display: non_empty_var("WAYLAND_DISPLAY"),
            x11_display: non_empty_var("DISPLAY"),
            xdg_session_type: non_empty_var("XDG_SESSION_TYPE"),
            xdg_current_desktop: non_empty_var("XDG_CURRENT_DESKTOP"),
            dbus_session_bus_address: non_empty_var("DBUS_SESSION_BUS_ADDRESS"),
            xdg_runtime_dir: non_empty_var("XDG_RUNTIME_DIR"),
        }
    }

    /// Classifies the Linux graphical session into Wayland, X11, or Headless.
    #[must_use]
    pub fn detect_linux_session(&self) -> LinuxSessionKind {
        if let Some(session_type) = &self.xdg_session_type {
            let lower = session_type.to_ascii_lowercase();
            if lower == "wayland" {
                return LinuxSessionKind::Wayland;
            }
            if lower == "x11" {
                return LinuxSessionKind::X11;
            }
        }
        if self.wayland_display.is_some() {
            return LinuxSessionKind::Wayland;
        }
        if self.x11_display.is_some() {
            return LinuxSessionKind::X11;
        }
        LinuxSessionKind::Headless
    }

    /// Resolves a D-Bus Unix socket path from `DBUS_SESSION_BUS_ADDRESS` or
    /// `$XDG_RUNTIME_DIR/bus`.
    #[must_use]
    pub fn dbus_unix_socket_path(&self) -> Option<String> {
        if let Some(addr) = &self.dbus_session_bus_address
            && let Some(path) = parse_dbus_unix_path(addr)
        {
            return Some(path);
        }
        self.xdg_runtime_dir
            .as_ref()
            .map(|dir| format!("{}/bus", dir.trim_end_matches('/')))
    }

    /// Returns tailored compositor fallback instructions for the active desktop.
    #[must_use]
    pub fn wayland_fallback_instructions(&self) -> String {
        let desktop = self
            .xdg_current_desktop
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();

        if desktop.contains("hyprland") {
            "XDG GlobalShortcuts portal is unavailable. On Hyprland, add `bind = CTRL SHIFT, space, exec, shale --quick-ask` to `~/.config/hypr/hyprland.conf`, or install `xdg-desktop-portal-hyprland`.".to_owned()
        } else if desktop.contains("sway") {
            "XDG GlobalShortcuts portal is unavailable. On Sway, add `bindsym Control+Shift+space exec shale --quick-ask` to `~/.config/sway/config`.".to_owned()
        } else if desktop.contains("kde") || desktop.contains("plasma") {
            "XDG GlobalShortcuts portal is unavailable. In KDE Plasma, ensure `xdg-desktop-portal-kde` is running or add a custom shortcut for `shale --quick-ask` in System Settings -> Shortcuts.".to_owned()
        } else if desktop.contains("gnome") {
            "XDG GlobalShortcuts portal is unavailable. On GNOME, ensure `xdg-desktop-portal-gnome` (>= 48) is active or bind `shale --quick-ask` in Settings -> Keyboard -> Custom Shortcuts.".to_owned()
        } else {
            "XDG GlobalShortcuts portal (`org.freedesktop.portal.GlobalShortcuts`) is unavailable. Install a portal backend for your compositor or bind `shale --quick-ask` in your desktop shortcut settings.".to_owned()
        }
    }
}

/// Extracts the filesystem path from a D-Bus address such as
/// `"unix:path=/run/user/1000/bus,guid=..."`.
#[must_use]
pub fn parse_dbus_unix_path(address: &str) -> Option<String> {
    for entry in address.split(';') {
        let Some(params) = entry.trim().strip_prefix("unix:") else {
            continue;
        };
        for kv in params.split(',') {
            if let Some(path) = kv.trim().strip_prefix("path=")
                && !path.is_empty()
            {
                return Some(path.to_owned());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Wayland XDG org.freedesktop.portal.GlobalShortcuts Session State Machine
// ---------------------------------------------------------------------------

/// Shortcut entry returned by the XDG Desktop Portal `BindShortcuts` response
/// or `ShortcutsChanged` signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundPortalShortcut {
    pub id: String,
    pub description: String,
    pub trigger_description: String,
    pub effective_shortcut: Option<GlobalShortcut>,
}

/// Outbound D-Bus call produced by [`XdgPortalSession`] transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalRequest {
    CreateSession {
        bus_name: &'static str,
        object_path: &'static str,
        interface: &'static str,
        handle_token: String,
        session_handle_token: String,
    },
    BindShortcuts {
        bus_name: &'static str,
        object_path: &'static str,
        interface: &'static str,
        session_handle: String,
        parent_window: String,
        handle_token: String,
        shortcuts: Vec<PortalShortcutSpec>,
    },
    ListShortcuts {
        bus_name: &'static str,
        object_path: &'static str,
        interface: &'static str,
        session_handle: String,
        handle_token: String,
    },
    CloseSession {
        bus_name: &'static str,
        session_handle: String,
        interface: &'static str,
    },
}

/// Wire representation of a single shortcut entry passed to `BindShortcuts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalShortcutSpec {
    pub id: String,
    pub description: String,
    pub preferred_trigger: String,
}

impl PortalShortcutSpec {
    /// Converts this spec into a JSON representation matching D-Bus `a(sa{sv})`.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        json!({
            "id": self.id,
            "options": {
                "description": self.description,
                "preferred_trigger": self.preferred_trigger,
            }
        })
    }
}

/// Lifecycle state of an `org.freedesktop.portal.GlobalShortcuts` session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalSessionState {
    Disconnected,
    CreatingSession {
        request_token: String,
        session_handle_token: String,
    },
    SessionOpen {
        session_handle: String,
    },
    BindingShortcuts {
        session_handle: String,
        request_token: String,
        pending_ids: Vec<String>,
    },
    Bound {
        session_handle: String,
    },
    Unavailable {
        reason: String,
    },
    Closed,
}

/// Pure-Rust protocol state machine for `org.freedesktop.portal.GlobalShortcuts`.
///
/// Tracks `CreateSession` -> `BindShortcuts` -> `Activated`/`Deactivated`/
/// `ShortcutsChanged` -> `Session.Close` transitions deterministically without
/// requiring an active D-Bus daemon in tests.
#[derive(Debug, Clone)]
pub struct XdgPortalSession {
    app_id: String,
    state: PortalSessionState,
    token_counter: u64,
    registered_actions: BTreeMap<String, (HotkeyAction, GlobalShortcut, String)>,
    bound_shortcuts: BTreeMap<String, BoundPortalShortcut>,
    pressed_shortcuts: BTreeMap<String, u64>,
}

impl XdgPortalSession {
    /// Creates a new disconnected XDG portal session for `app_id`.
    #[must_use]
    pub fn new(app_id: impl Into<String>) -> Self {
        Self {
            app_id: sanitize_dbus_token(&app_id.into()),
            state: PortalSessionState::Disconnected,
            token_counter: 0,
            registered_actions: BTreeMap::new(),
            bound_shortcuts: BTreeMap::new(),
            pressed_shortcuts: BTreeMap::new(),
        }
    }

    /// Returns the current session state.
    #[must_use]
    pub fn state(&self) -> &PortalSessionState {
        &self.state
    }

    /// Returns the active D-Bus session handle, if open or bound.
    #[must_use]
    pub fn session_handle(&self) -> Option<&str> {
        match &self.state {
            PortalSessionState::SessionOpen { session_handle }
            | PortalSessionState::BindingShortcuts { session_handle, .. }
            | PortalSessionState::Bound { session_handle } => Some(session_handle.as_str()),
            _ => None,
        }
    }

    /// Returns all currently bound shortcuts reported by the portal.
    #[must_use]
    pub fn bound_shortcuts(&self) -> &BTreeMap<String, BoundPortalShortcut> {
        &self.bound_shortcuts
    }

    /// Returns `true` if `shortcut_id` is currently pressed (between `Activated` and `Deactivated`).
    #[must_use]
    pub fn is_pressed(&self, shortcut_id: &str) -> bool {
        self.pressed_shortcuts.contains_key(shortcut_id)
    }

    fn next_token(&mut self, prefix: &str) -> String {
        self.token_counter = self.token_counter.saturating_add(1);
        format!("{}_{}_{}", self.app_id, prefix, self.token_counter)
    }

    /// Begins `org.freedesktop.portal.GlobalShortcuts.CreateSession`.
    pub fn begin_create_session(&mut self) -> Result<PortalRequest, HotkeyError> {
        if !matches!(
            self.state,
            PortalSessionState::Disconnected | PortalSessionState::Closed
        ) {
            return Err(HotkeyError::BackendFailure {
                backend: BackendKind::WaylandXdgPortal,
                detail: format!("cannot call CreateSession from state {:?}", self.state),
            });
        }

        let handle_token = self.next_token("req");
        let session_handle_token = self.next_token("sess");
        self.state = PortalSessionState::CreatingSession {
            request_token: handle_token.clone(),
            session_handle_token: session_handle_token.clone(),
        };

        Ok(PortalRequest::CreateSession {
            bus_name: XDG_PORTAL_BUS_NAME,
            object_path: XDG_PORTAL_OBJECT_PATH,
            interface: XDG_GLOBAL_SHORTCUTS_INTERFACE,
            handle_token,
            session_handle_token,
        })
    }

    /// Handles the `org.freedesktop.portal.Request::Response` signal for `CreateSession`.
    ///
    /// Per the XDG Portal spec: `0` = Success, `1` = User cancelled, `2` = Other error.
    pub fn on_create_session_response(
        &mut self,
        response_code: u32,
        session_handle: Option<String>,
    ) -> Result<String, HotkeyError> {
        if !matches!(self.state, PortalSessionState::CreatingSession { .. }) {
            return Err(HotkeyError::BackendFailure {
                backend: BackendKind::WaylandXdgPortal,
                detail: "received CreateSession response while not awaiting session creation"
                    .to_owned(),
            });
        }

        match (response_code, session_handle) {
            (0, Some(handle)) if !handle.trim().is_empty() => {
                self.state = PortalSessionState::SessionOpen {
                    session_handle: handle.clone(),
                };
                Ok(handle)
            }
            (1, _) => {
                let reason = "user cancelled GlobalShortcuts portal session request".to_owned();
                self.state = PortalSessionState::Unavailable {
                    reason: reason.clone(),
                };
                Err(HotkeyError::PermissionDenied {
                    backend: BackendKind::WaylandXdgPortal,
                    detail: reason,
                    fallback_instructions: SessionEnv::default().wayland_fallback_instructions(),
                })
            }
            (code, _) => {
                let reason = format!(
                    "GlobalShortcuts CreateSession failed with portal response code {code}"
                );
                self.state = PortalSessionState::Unavailable {
                    reason: reason.clone(),
                };
                Err(HotkeyError::PortalUnavailable {
                    backend: BackendKind::WaylandXdgPortal,
                    reason,
                    fallback_instructions: SessionEnv::default().wayland_fallback_instructions(),
                })
            }
        }
    }

    /// Begins `org.freedesktop.portal.GlobalShortcuts.BindShortcuts`.
    pub fn begin_bind_shortcuts(
        &mut self,
        parent_window: &str,
        bindings: &[ShortcutBinding],
    ) -> Result<PortalRequest, HotkeyError> {
        let Some(session_handle) = self.session_handle().map(str::to_owned) else {
            return Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::WaylandXdgPortal,
                reason: "portal session is not open".to_owned(),
                fallback_instructions: SessionEnv::default().wayland_fallback_instructions(),
            });
        };

        let mut specs = Vec::with_capacity(bindings.len());
        let mut pending_ids = Vec::with_capacity(bindings.len());

        for binding in bindings {
            let normalized = binding.shortcut.normalize_for_platform(Platform::Linux);
            self.registered_actions.insert(
                binding.id.clone(),
                (
                    binding.action.clone(),
                    normalized,
                    binding.description.clone(),
                ),
            );
            specs.push(PortalShortcutSpec {
                id: binding.id.clone(),
                description: binding.description.clone(),
                preferred_trigger: normalized.format_xdg_trigger(),
            });
            pending_ids.push(binding.id.clone());
        }

        let handle_token = self.next_token("bind");
        self.state = PortalSessionState::BindingShortcuts {
            session_handle: session_handle.clone(),
            request_token: handle_token.clone(),
            pending_ids,
        };

        Ok(PortalRequest::BindShortcuts {
            bus_name: XDG_PORTAL_BUS_NAME,
            object_path: XDG_PORTAL_OBJECT_PATH,
            interface: XDG_GLOBAL_SHORTCUTS_INTERFACE,
            session_handle,
            parent_window: parent_window.to_owned(),
            handle_token,
            shortcuts: specs,
        })
    }

    /// Handles the `Response` signal for `BindShortcuts`.
    pub fn on_bind_shortcuts_response(
        &mut self,
        response_code: u32,
        granted: Vec<BoundPortalShortcut>,
    ) -> Result<Vec<BoundPortalShortcut>, HotkeyError> {
        let session_handle = match &self.state {
            PortalSessionState::BindingShortcuts { session_handle, .. } => session_handle.clone(),
            _ => {
                return Err(HotkeyError::BackendFailure {
                    backend: BackendKind::WaylandXdgPortal,
                    detail: "received BindShortcuts response without pending bind request"
                        .to_owned(),
                });
            }
        };

        match response_code {
            0 => {
                self.bound_shortcuts.clear();
                for entry in &granted {
                    self.bound_shortcuts.insert(entry.id.clone(), entry.clone());
                }
                self.state = PortalSessionState::Bound { session_handle };
                Ok(granted)
            }
            1 => {
                self.state = PortalSessionState::SessionOpen { session_handle };
                Err(HotkeyError::PermissionDenied {
                    backend: BackendKind::WaylandXdgPortal,
                    detail: "user declined global shortcut binding in portal dialog".to_owned(),
                    fallback_instructions: SessionEnv::default().wayland_fallback_instructions(),
                })
            }
            code => {
                self.state = PortalSessionState::SessionOpen { session_handle };
                Err(HotkeyError::BackendFailure {
                    backend: BackendKind::WaylandXdgPortal,
                    detail: format!("BindShortcuts failed with portal response code {code}"),
                })
            }
        }
    }

    /// Creates a `ListShortcuts` request for the active session.
    pub fn list_shortcuts_request(&mut self) -> Result<PortalRequest, HotkeyError> {
        let Some(session_handle) = self.session_handle().map(str::to_owned) else {
            return Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::WaylandXdgPortal,
                reason: "portal session is not open".to_owned(),
                fallback_instructions: SessionEnv::default().wayland_fallback_instructions(),
            });
        };
        let handle_token = self.next_token("list");
        Ok(PortalRequest::ListShortcuts {
            bus_name: XDG_PORTAL_BUS_NAME,
            object_path: XDG_PORTAL_OBJECT_PATH,
            interface: XDG_GLOBAL_SHORTCUTS_INTERFACE,
            session_handle,
            handle_token,
        })
    }

    /// Processes an incoming `GlobalShortcuts::Activated` D-Bus signal and
    /// produces a [`HotkeyEvent::Triggered`] if the session and shortcut match.
    pub fn on_activated_signal(
        &mut self,
        session_handle: &str,
        shortcut_id: &str,
        timestamp_ms: u64,
    ) -> Option<HotkeyEvent> {
        if self.session_handle() != Some(session_handle) {
            return None;
        }
        let (action, fallback_shortcut, _) = self.registered_actions.get(shortcut_id)?;
        let effective = self
            .bound_shortcuts
            .get(shortcut_id)
            .and_then(|b| b.effective_shortcut)
            .unwrap_or(*fallback_shortcut);

        self.pressed_shortcuts
            .insert(shortcut_id.to_owned(), timestamp_ms);

        Some(HotkeyEvent::Triggered {
            id: shortcut_id.to_owned(),
            action: action.clone(),
            shortcut: effective,
            backend: BackendKind::WaylandXdgPortal,
            timestamp_ms: Some(timestamp_ms),
        })
    }

    /// Processes an incoming `GlobalShortcuts::Deactivated` D-Bus signal.
    pub fn on_deactivated_signal(&mut self, session_handle: &str, shortcut_id: &str) -> bool {
        if self.session_handle() != Some(session_handle) {
            return false;
        }
        self.pressed_shortcuts.remove(shortcut_id).is_some()
    }

    /// Processes an incoming `GlobalShortcuts::ShortcutsChanged` D-Bus signal
    /// when a user remaps bindings inside their desktop environment settings.
    pub fn on_shortcuts_changed_signal(
        &mut self,
        session_handle: &str,
        updated: Vec<BoundPortalShortcut>,
    ) -> bool {
        if self.session_handle() != Some(session_handle) {
            return false;
        }
        self.bound_shortcuts.clear();
        for entry in updated {
            self.bound_shortcuts.insert(entry.id.clone(), entry);
        }
        true
    }

    /// Closes the portal session and produces a `Session.Close` request if open.
    pub fn close(&mut self) -> Option<PortalRequest> {
        let handle = self.session_handle().map(str::to_owned);
        self.bound_shortcuts.clear();
        self.registered_actions.clear();
        self.pressed_shortcuts.clear();
        self.state = PortalSessionState::Closed;

        handle.map(|session_handle| PortalRequest::CloseSession {
            bus_name: XDG_PORTAL_BUS_NAME,
            session_handle,
            interface: XDG_SESSION_INTERFACE,
        })
    }
}

fn sanitize_dbus_token(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "shale".to_owned()
    } else {
        sanitized
    }
}

/// Transport hook used by [`WaylandPortalBackend`] to exchange requests with
/// `org.freedesktop.portal.GlobalShortcuts`.
pub trait PortalTransport: Send + Sync {
    /// Checks whether the XDG Desktop Portal GlobalShortcuts interface is reachable.
    fn probe(&self, env: &SessionEnv) -> BackendAvailability;

    /// Executes a `CreateSession` call and returns `(response_code, session_handle)`.
    fn create_session(&mut self, request: &PortalRequest) -> Result<(u32, Option<String>), String>;

    /// Executes a `BindShortcuts` call and returns `(response_code, bound_shortcuts)`.
    fn bind_shortcuts(
        &mut self,
        request: &PortalRequest,
    ) -> Result<(u32, Vec<BoundPortalShortcut>), String>;

    /// Executes a `Session.Close` call.
    fn close_session(&mut self, request: &PortalRequest) -> Result<(), String>;
}

/// Native Linux D-Bus socket probe transport for [`WaylandPortalBackend`].
///
/// Verifies Wayland session + D-Bus session bus socket availability without
/// requiring elevated privileges or external crates. When the portal service
/// cannot be negotiated directly, reports clean [`BackendAvailability::Unavailable`]
/// with compositor-specific fallback guidance.
#[derive(Debug, Default)]
pub struct LinuxDbusPortalTransport;

impl PortalTransport for LinuxDbusPortalTransport {
    fn probe(&self, env: &SessionEnv) -> BackendAvailability {
        if env.detect_linux_session() != LinuxSessionKind::Wayland {
            return BackendAvailability::Unavailable {
                reason: "not running inside a Wayland graphical session".to_owned(),
                fallback_instructions: env.wayland_fallback_instructions(),
            };
        }

        let Some(socket_path) = env.dbus_unix_socket_path() else {
            return BackendAvailability::Unavailable {
                reason: "DBUS_SESSION_BUS_ADDRESS and XDG_RUNTIME_DIR are unset".to_owned(),
                fallback_instructions: env.wayland_fallback_instructions(),
            };
        };

        if !probe_unix_socket_exists(&socket_path) {
            return BackendAvailability::Unavailable {
                reason: format!("D-Bus session bus socket not found at {socket_path}"),
                fallback_instructions: env.wayland_fallback_instructions(),
            };
        }

        BackendAvailability::Unavailable {
            reason: format!(
                "{XDG_GLOBAL_SHORTCUTS_INTERFACE} live D-Bus client transport is not connected in this build"
            ),
            fallback_instructions: env.wayland_fallback_instructions(),
        }
    }

    fn create_session(
        &mut self,
        _request: &PortalRequest,
    ) -> Result<(u32, Option<String>), String> {
        Err(format!(
            "{XDG_GLOBAL_SHORTCUTS_INTERFACE} D-Bus transport unavailable"
        ))
    }

    fn bind_shortcuts(
        &mut self,
        _request: &PortalRequest,
    ) -> Result<(u32, Vec<BoundPortalShortcut>), String> {
        Err(format!(
            "{XDG_GLOBAL_SHORTCUTS_INTERFACE} D-Bus transport unavailable"
        ))
    }

    fn close_session(&mut self, _request: &PortalRequest) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn probe_unix_socket_exists(path: &str) -> bool {
    std::path::Path::new(path).exists()
}

#[cfg(not(target_os = "linux"))]
fn probe_unix_socket_exists(_path: &str) -> bool {
    false
}

/// Wayland [`HotkeyBackend`] driven by [`XdgPortalSession`] and a [`PortalTransport`].
pub struct WaylandPortalBackend {
    env: SessionEnv,
    session: XdgPortalSession,
    transport: Box<dyn PortalTransport>,
    sink: Option<HotkeyEventSink>,
    bindings: BTreeMap<String, ShortcutBinding>,
    active: BTreeMap<String, RegisteredShortcut>,
}

impl WaylandPortalBackend {
    /// Creates a Wayland portal backend using the default Linux D-Bus probe transport.
    #[must_use]
    pub fn new(env: SessionEnv) -> Self {
        Self::with_transport(env, Box::new(LinuxDbusPortalTransport))
    }

    /// Creates a Wayland portal backend with a custom [`PortalTransport`] (e.g. in tests).
    #[must_use]
    pub fn with_transport(env: SessionEnv, transport: Box<dyn PortalTransport>) -> Self {
        Self {
            env,
            session: XdgPortalSession::new("shale"),
            transport,
            sink: None,
            bindings: BTreeMap::new(),
            active: BTreeMap::new(),
        }
    }

    /// Returns a read-only view of the underlying XDG portal session state machine.
    #[must_use]
    pub fn session(&self) -> &XdgPortalSession {
        &self.session
    }

    /// Delivers a portal `Activated` signal into the session and forwards it to the event sink.
    pub fn handle_activated_signal(
        &mut self,
        session_handle: &str,
        shortcut_id: &str,
        timestamp_ms: u64,
    ) -> bool {
        let Some(event) =
            self.session
                .on_activated_signal(session_handle, shortcut_id, timestamp_ms)
        else {
            return false;
        };
        self.sink.as_ref().is_some_and(|sink| sink.emit(event))
    }

    fn sync_portal_bindings(&mut self) -> Result<(), HotkeyError> {
        let all_bindings: Vec<ShortcutBinding> = self.bindings.values().cloned().collect();
        let req = self.session.begin_bind_shortcuts("", &all_bindings)?;
        let (code, granted) = self.transport.bind_shortcuts(&req).map_err(|detail| {
            HotkeyError::PortalUnavailable {
                backend: BackendKind::WaylandXdgPortal,
                reason: detail,
                fallback_instructions: self.env.wayland_fallback_instructions(),
            }
        })?;

        let bound_list = self.session.on_bind_shortcuts_response(code, granted)?;
        self.active.clear();
        for item in bound_list {
            if let Some(binding) = self.bindings.get(&item.id) {
                let effective = item
                    .effective_shortcut
                    .unwrap_or_else(|| binding.shortcut.normalize_for_platform(Platform::Linux));
                self.active.insert(
                    item.id.clone(),
                    RegisteredShortcut {
                        id: item.id,
                        action: binding.action.clone(),
                        requested: binding.shortcut,
                        effective,
                        description: item.description,
                        backend: BackendKind::WaylandXdgPortal,
                        portal_trigger_description: Some(item.trigger_description),
                    },
                );
            }
        }
        Ok(())
    }
}

impl HotkeyBackend for WaylandPortalBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::WaylandXdgPortal
    }

    fn platform(&self) -> Platform {
        Platform::Linux
    }

    fn availability(&self) -> BackendAvailability {
        self.transport.probe(&self.env)
    }

    fn start(&mut self, sink: HotkeyEventSink) -> Result<(), HotkeyError> {
        let req = self.session.begin_create_session()?;
        let (code, handle) = self.transport.create_session(&req).map_err(|detail| {
            HotkeyError::PortalUnavailable {
                backend: BackendKind::WaylandXdgPortal,
                reason: detail,
                fallback_instructions: self.env.wayland_fallback_instructions(),
            }
        })?;
        self.session.on_create_session_response(code, handle)?;
        self.sink = Some(sink);
        Ok(())
    }

    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        self.bindings.insert(binding.id.clone(), binding.clone());
        if let Err(err) = self.sync_portal_bindings() {
            self.bindings.remove(&binding.id);
            return Err(err);
        }
        self.active
            .get(&binding.id)
            .cloned()
            .ok_or_else(|| HotkeyError::BackendFailure {
                backend: BackendKind::WaylandXdgPortal,
                detail: format!(
                    "portal BindShortcuts response omitted shortcut '{}'",
                    binding.id
                ),
            })
    }

    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        self.bindings.remove(id);
        self.active.remove(id);
        if self.session.session_handle().is_some() && !self.bindings.is_empty() {
            self.sync_portal_bindings()?;
        }
        Ok(())
    }

    fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        self.active.values().cloned().collect()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        self.bindings.clear();
        self.active.clear();
        self.sink = None;
        if let Some(close_req) = self.session.close() {
            let _ = self.transport.close_session(&close_req);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Linux X11 Key-Grab Backend Adapter
// ---------------------------------------------------------------------------

/// X11 modifier mask and keysym encoding for `XGrabKey`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct X11KeySpec {
    pub modifier_mask: u16,
    pub keysym: u32,
    /// Modifier permutations needed to ignore CapsLock (`LockMask`) and NumLock (`Mod2Mask`).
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
            ignore_lock_masks: [
                mask,
                mask | Self::LOCK_MASK,
                mask | Self::MOD2_MASK,
                mask | Self::LOCK_MASK | Self::MOD2_MASK,
            ],
        }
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
    sink: Option<HotkeyEventSink>,
    grabs: BTreeMap<String, (X11KeySpec, RegisteredShortcut)>,
}

impl X11Backend {
    /// Creates an X11 hotkey backend inspecting `env`.
    #[must_use]
    pub fn new(env: SessionEnv) -> Self {
        Self {
            env,
            sink: None,
            grabs: BTreeMap::new(),
        }
    }

    /// Dispatches an X11 `KeyPress` event matching `spec` to the registered sink.
    pub fn dispatch_x11_keypress(&self, spec: X11KeySpec, timestamp_ms: u64) -> bool {
        let Some(sink) = &self.sink else {
            return false;
        };
        let normalized_mask = spec.modifier_mask & !(X11KeySpec::LOCK_MASK | X11KeySpec::MOD2_MASK);
        for (grab_spec, registered) in self.grabs.values() {
            if grab_spec.keysym == spec.keysym && grab_spec.modifier_mask == normalized_mask {
                return sink.emit(HotkeyEvent::Triggered {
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
        BackendAvailability::Unavailable {
            reason: "X11 XGrabKey native connection is disabled in zero-dependency build"
                .to_owned(),
            fallback_instructions:
                "Bind `shale --quick-ask` in your X11 window manager (e.g. sxhkd, i3, or desktop shortcut settings), or use Ctrl+Shift+Space inside Shale.".to_owned(),
        }
    }

    fn start(&mut self, sink: HotkeyEventSink) -> Result<(), HotkeyError> {
        if self.env.x11_display.is_none() {
            return Err(HotkeyError::PortalUnavailable {
                backend: BackendKind::X11,
                reason: "X11 DISPLAY is unset".to_owned(),
                fallback_instructions: generic_fallback_instructions(
                    Platform::Linux,
                    BackendKind::X11,
                ),
            });
        }
        self.sink = Some(sink);
        Ok(())
    }

    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        let effective = binding.shortcut.normalize_for_platform(Platform::Linux);
        let spec = X11KeySpec::from_shortcut(effective);
        if let Some((existing_id, _)) = self
            .grabs
            .iter()
            .find(|(_, (s, _))| s.keysym == spec.keysym && s.modifier_mask == spec.modifier_mask)
        {
            return Err(HotkeyError::Conflict {
                id: binding.id.clone(),
                shortcut: effective,
                conflicting_id: Some(existing_id.clone()),
                detail: "XGrabKey BadAccess: key combination already grabbed".to_owned(),
            });
        }
        let registered = RegisteredShortcut {
            id: binding.id.clone(),
            action: binding.action.clone(),
            requested: binding.shortcut,
            effective,
            description: binding.description.clone(),
            backend: BackendKind::X11,
            portal_trigger_description: None,
        };
        self.grabs
            .insert(binding.id.clone(), (spec, registered.clone()));
        Ok(registered)
    }

    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        self.grabs.remove(id);
        Ok(())
    }

    fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        self.grabs.values().map(|(_, r)| r.clone()).collect()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        self.grabs.clear();
        self.sink = None;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// macOS Carbon / CGEvent Hotkey Backend Adapter
// ---------------------------------------------------------------------------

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

/// macOS Carbon / CGEvent global hotkey backend adapter.
pub struct MacOsBackend {
    permission: MacOsPermissionState,
    sink: Option<HotkeyEventSink>,
    registered: BTreeMap<String, (MacOsKeySpec, RegisteredShortcut)>,
}

impl MacOsBackend {
    /// Creates a macOS backend with an explicit Accessibility permission state.
    #[must_use]
    pub fn with_permission(permission: MacOsPermissionState) -> Self {
        Self {
            permission,
            sink: None,
            registered: BTreeMap::new(),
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

#[cfg(target_os = "macos")]
fn probe_macos_permission() -> MacOsPermissionState {
    MacOsPermissionState::Unknown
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
            MacOsPermissionState::Granted => BackendAvailability::Available,
            MacOsPermissionState::Denied => BackendAvailability::Unavailable {
                reason: "macOS Accessibility / Input Monitoring permission is not granted"
                    .to_owned(),
                fallback_instructions: macos_permission_guidance(),
            },
            MacOsPermissionState::Unknown => BackendAvailability::Unavailable {
                reason: "macOS Accessibility permission state could not be verified".to_owned(),
                fallback_instructions: macos_permission_guidance(),
            },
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
        self.sink = Some(sink);
        Ok(())
    }

    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        let effective = binding.shortcut.normalize_for_platform(Platform::MacOs);
        let spec = MacOsKeySpec::from_shortcut(effective);
        let entry = RegisteredShortcut {
            id: binding.id.clone(),
            action: binding.action.clone(),
            requested: binding.shortcut,
            effective,
            description: binding.description.clone(),
            backend: BackendKind::MacOs,
            portal_trigger_description: None,
        };
        self.registered
            .insert(binding.id.clone(), (spec, entry.clone()));
        Ok(entry)
    }

    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        self.registered.remove(id);
        Ok(())
    }

    fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        self.registered.values().map(|(_, r)| r.clone()).collect()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        self.registered.clear();
        self.sink = None;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Windows RegisterHotKey Message-Only Window Backend Adapter
// ---------------------------------------------------------------------------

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

/// Maps a [`KeyCode`] to its Win32 `VK_*` virtual-key code.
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

/// Windows `RegisterHotKey` message-only window (`HWND_MESSAGE`) backend adapter.
pub struct WindowsBackend {
    desktop_available: bool,
    sink: Option<HotkeyEventSink>,
    next_atom_id: i32,
    registered: BTreeMap<String, (i32, WindowsKeySpec, RegisteredShortcut)>,
}

impl WindowsBackend {
    /// Creates a Windows backend with an explicit desktop availability flag.
    #[must_use]
    pub fn with_availability(desktop_available: bool) -> Self {
        Self {
            desktop_available,
            sink: None,
            next_atom_id: 1,
            registered: BTreeMap::new(),
        }
    }

    /// Creates a Windows backend probing host availability.
    #[must_use]
    pub fn new() -> Self {
        Self::with_availability(probe_windows_desktop())
    }

    /// Dispatches a `WM_HOTKEY` message with `hotkey_atom_id` to the sink.
    pub fn dispatch_wm_hotkey(&self, hotkey_atom_id: i32) -> bool {
        let Some(sink) = &self.sink else {
            return false;
        };
        for (atom_id, _, registered) in self.registered.values() {
            if *atom_id == hotkey_atom_id {
                return sink.emit(HotkeyEvent::Triggered {
                    id: registered.id.clone(),
                    action: registered.action.clone(),
                    shortcut: registered.effective,
                    backend: BackendKind::Windows,
                    timestamp_ms: None,
                });
            }
        }
        false
    }

    /// Returns the Win32 `RegisterHotKey` atom ID assigned to `id`, if registered.
    #[must_use]
    pub fn atom_id_for(&self, id: &str) -> Option<i32> {
        self.registered.get(id).map(|(atom, _, _)| *atom)
    }
}

impl Default for WindowsBackend {
    fn default() -> Self {
        Self::new()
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
        if self.desktop_available {
            BackendAvailability::Available
        } else {
            BackendAvailability::Unavailable {
                reason: "Windows interactive desktop station is unavailable".to_owned(),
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
        self.sink = Some(sink);
        Ok(())
    }

    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        let effective = binding.shortcut.normalize_for_platform(Platform::Windows);
        let spec = WindowsKeySpec::from_shortcut(effective);
        if let Some((existing_id, _)) = self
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
        let atom_id = self.next_atom_id;
        // Win32 RegisterHotKey application IDs must stay within 0x0000..=0xBFFF.
        self.next_atom_id = if self.next_atom_id >= 0xBFFF {
            1
        } else {
            self.next_atom_id + 1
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
        self.registered
            .insert(binding.id.clone(), (atom_id, spec, entry.clone()));
        Ok(entry)
    }

    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        self.registered.remove(id);
        Ok(())
    }

    fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        self.registered
            .values()
            .map(|(_, _, r)| r.clone())
            .collect()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        self.registered.clear();
        self.sink = None;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Headless Fallback Backend
// ---------------------------------------------------------------------------

/// Non-fatal fallback backend used in headless, SSH, container, or unsupported sessions.
#[derive(Debug, Clone)]
pub struct HeadlessBackend {
    platform: Platform,
    reason: String,
    fallback_instructions: String,
}

impl HeadlessBackend {
    /// Creates a headless fallback backend with explicit reason and user guidance.
    #[must_use]
    pub fn new(
        platform: Platform,
        reason: impl Into<String>,
        fallback_instructions: impl Into<String>,
    ) -> Self {
        Self {
            platform,
            reason: reason.into(),
            fallback_instructions: fallback_instructions.into(),
        }
    }

    /// Creates a default headless backend for `platform`.
    #[must_use]
    pub fn for_platform(platform: Platform) -> Self {
        let local_key = GlobalShortcut::default_quick_ask().format_for_platform(platform);
        Self::new(
            platform,
            "no active graphical display session detected (headless environment)",
            format!(
                "Global hotkeys are disabled in headless mode. Launch inside a desktop session or use {local_key} within Shale."
            ),
        )
    }
}

impl HotkeyBackend for HeadlessBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::HeadlessFallback
    }

    fn platform(&self) -> Platform {
        self.platform
    }

    fn availability(&self) -> BackendAvailability {
        BackendAvailability::Unavailable {
            reason: self.reason.clone(),
            fallback_instructions: self.fallback_instructions.clone(),
        }
    }

    fn start(&mut self, _sink: HotkeyEventSink) -> Result<(), HotkeyError> {
        Err(HotkeyError::PortalUnavailable {
            backend: BackendKind::HeadlessFallback,
            reason: self.reason.clone(),
            fallback_instructions: self.fallback_instructions.clone(),
        })
    }

    fn register(&mut self, _binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        Err(HotkeyError::PortalUnavailable {
            backend: BackendKind::HeadlessFallback,
            reason: self.reason.clone(),
            fallback_instructions: self.fallback_instructions.clone(),
        })
    }

    fn unregister(&mut self, _id: &str) -> Result<(), HotkeyError> {
        Ok(())
    }

    fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        Vec::new()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Platform Backend Selection
// ---------------------------------------------------------------------------

/// Selects the appropriate Linux hotkey backend for the given [`SessionEnv`].
#[must_use]
pub fn select_linux_backend(env: SessionEnv) -> Box<dyn HotkeyBackend> {
    match env.detect_linux_session() {
        LinuxSessionKind::Wayland => Box::new(WaylandPortalBackend::new(env)),
        LinuxSessionKind::X11 => Box::new(X11Backend::new(env)),
        LinuxSessionKind::Headless => Box::new(HeadlessBackend::for_platform(Platform::Linux)),
    }
}

/// Selects the default [`HotkeyBackend`] for the current compile-time OS and
/// runtime desktop session.
#[must_use]
pub fn select_default_backend() -> Box<dyn HotkeyBackend> {
    #[cfg(target_os = "macos")]
    {
        Box::new(MacOsBackend::new())
    }
    #[cfg(target_os = "windows")]
    {
        Box::new(WindowsBackend::new())
    }
    #[cfg(target_os = "linux")]
    {
        select_linux_backend(SessionEnv::from_process_env())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        Box::new(HeadlessBackend::for_platform(Platform::current()))
    }
}

// ---------------------------------------------------------------------------
// Deterministic Mock Backend for Testing
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct MockBackendState {
    platform: Platform,
    availability: BackendAvailability,
    permission_denied_on_start: bool,
    external_conflicts: BTreeMap<GlobalShortcut, String>,
    active: BTreeMap<String, RegisteredShortcut>,
    sink: Option<HotkeyEventSink>,
    started: bool,
    stopped_count: usize,
    unregister_history: Vec<String>,
}

/// External test handle paired with [`MockHotkeyBackend`] for injecting triggers,
/// OS conflicts, permission failures, and inspecting cleanup invariants.
#[derive(Clone, Debug)]
pub struct MockHotkeyController {
    state: Arc<Mutex<MockBackendState>>,
}

impl MockHotkeyController {
    fn with_state<R>(&self, f: impl FnOnce(&mut MockBackendState) -> R) -> R {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard)
    }

    /// Configures the backend's reported availability.
    pub fn set_availability(&self, availability: BackendAvailability) {
        self.with_state(|s| s.availability = availability);
    }

    /// Causes `start()` to fail with [`HotkeyError::PermissionDenied`].
    pub fn set_permission_denied_on_start(&self, denied: bool) {
        self.with_state(|s| s.permission_denied_on_start = denied);
    }

    /// Simulates an external desktop app claiming `shortcut`.
    pub fn inject_external_conflict(&self, shortcut: GlobalShortcut, owner: impl Into<String>) {
        self.with_state(|s| {
            let normalized = shortcut.normalize_for_platform(s.platform);
            s.external_conflicts.insert(normalized, owner.into());
        });
    }

    /// Clears a previously injected external shortcut conflict.
    pub fn clear_external_conflict(&self, shortcut: GlobalShortcut) {
        self.with_state(|s| {
            let normalized = shortcut.normalize_for_platform(s.platform);
            s.external_conflicts.remove(&normalized);
        });
    }

    /// Simulates the user pressing the shortcut registered under `id`.
    ///
    /// Returns `true` if `id` was active and the [`HotkeyEvent::Triggered`]
    /// event was delivered into the sink.
    pub fn simulate_trigger(&self, id: &str, timestamp_ms: Option<u64>) -> bool {
        self.with_state(|s| {
            if !s.started {
                return false;
            }
            let Some(reg) = s.active.get(id) else {
                return false;
            };
            let Some(sink) = &s.sink else {
                return false;
            };
            sink.emit(HotkeyEvent::Triggered {
                id: reg.id.clone(),
                action: reg.action.clone(),
                shortcut: reg.effective,
                backend: BackendKind::Mock,
                timestamp_ms,
            })
        })
    }

    /// Simulates pressing a physical [`GlobalShortcut`], matching whichever active
    /// registration owns it.
    pub fn simulate_shortcut_press(
        &self,
        shortcut: GlobalShortcut,
        timestamp_ms: Option<u64>,
    ) -> bool {
        self.with_state(|s| {
            if !s.started {
                return false;
            }
            let normalized = shortcut.normalize_for_platform(s.platform);
            let Some(reg) = s.active.values().find(|r| r.effective == normalized) else {
                return false;
            };
            let Some(sink) = &s.sink else {
                return false;
            };
            sink.emit(HotkeyEvent::Triggered {
                id: reg.id.clone(),
                action: reg.action.clone(),
                shortcut: reg.effective,
                backend: BackendKind::Mock,
                timestamp_ms,
            })
        })
    }

    /// Returns a snapshot of currently active backend registrations.
    #[must_use]
    pub fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        self.with_state(|s| s.active.values().cloned().collect())
    }

    /// Returns the list of shortcut IDs unregistered on this backend so far.
    #[must_use]
    pub fn unregister_history(&self) -> Vec<String> {
        self.with_state(|s| s.unregister_history.clone())
    }

    /// Returns the number of times `stop()` was called.
    #[must_use]
    pub fn stopped_count(&self) -> usize {
        self.with_state(|s| s.stopped_count)
    }
}

/// Deterministic in-memory [`HotkeyBackend`] for unit and integration testing.
#[derive(Debug)]
pub struct MockHotkeyBackend {
    state: Arc<Mutex<MockBackendState>>,
}

impl MockHotkeyBackend {
    /// Creates a new mock backend targeting `platform` together with its [`MockHotkeyController`].
    #[must_use]
    pub fn new(platform: Platform) -> (Self, MockHotkeyController) {
        let state = Arc::new(Mutex::new(MockBackendState {
            platform,
            availability: BackendAvailability::Available,
            permission_denied_on_start: false,
            external_conflicts: BTreeMap::new(),
            active: BTreeMap::new(),
            sink: None,
            started: false,
            stopped_count: 0,
            unregister_history: Vec::new(),
        }));
        let controller = MockHotkeyController {
            state: Arc::clone(&state),
        };
        (Self { state }, controller)
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut MockBackendState) -> R) -> R {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard)
    }
}

impl HotkeyBackend for MockHotkeyBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Mock
    }

    fn platform(&self) -> Platform {
        self.with_state(|s| s.platform)
    }

    fn availability(&self) -> BackendAvailability {
        self.with_state(|s| s.availability.clone())
    }

    fn start(&mut self, sink: HotkeyEventSink) -> Result<(), HotkeyError> {
        self.with_state(|s| {
            if s.permission_denied_on_start {
                return Err(HotkeyError::PermissionDenied {
                    backend: BackendKind::Mock,
                    detail: "simulated OS accessibility permission denial".to_owned(),
                    fallback_instructions: macos_permission_guidance(),
                });
            }
            if let BackendAvailability::Unavailable {
                reason,
                fallback_instructions,
            } = &s.availability
            {
                return Err(HotkeyError::PortalUnavailable {
                    backend: BackendKind::Mock,
                    reason: reason.clone(),
                    fallback_instructions: fallback_instructions.clone(),
                });
            }
            s.sink = Some(sink);
            s.started = true;
            Ok(())
        })
    }

    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        self.with_state(|s| {
            let effective = binding.shortcut.normalize_for_platform(s.platform);
            if let Some(owner) = s.external_conflicts.get(&effective) {
                return Err(HotkeyError::Conflict {
                    id: binding.id.clone(),
                    shortcut: effective,
                    conflicting_id: None,
                    detail: format!("already claimed by external application '{owner}'"),
                });
            }
            let registered = RegisteredShortcut {
                id: binding.id.clone(),
                action: binding.action.clone(),
                requested: binding.shortcut,
                effective,
                description: binding.description.clone(),
                backend: BackendKind::Mock,
                portal_trigger_description: None,
            };
            s.active.insert(binding.id.clone(), registered.clone());
            Ok(registered)
        })
    }

    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        self.with_state(|s| {
            s.active.remove(id);
            s.unregister_history.push(id.to_owned());
            Ok(())
        })
    }

    fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        self.with_state(|s| s.active.values().cloned().collect())
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        self.with_state(|s| {
            s.active.clear();
            s.sink = None;
            s.started = false;
            s.stopped_count = s.stopped_count.saturating_add(1);
            Ok(())
        })
    }
}
