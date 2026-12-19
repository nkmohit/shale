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
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use shale_core::{CoreEvent, NotificationLevel};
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
    if modifiers.is_empty() && !parsed_key.is_function_key() {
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
    if modifiers.is_empty() && !parsed_key.is_function_key() {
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

impl fmt::Display for RegistrationFailureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict {
                existing_id: Some(existing),
                detail,
            } => write!(f, "conflicts with '{existing}' ({detail})"),
            Self::Conflict {
                existing_id: None,
                detail,
            } => write!(f, "already in use ({detail})"),
            Self::PermissionDenied { detail } => write!(f, "permission denied ({detail})"),
            Self::ReservedBySystem { detail } => write!(f, "reserved by OS ({detail})"),
            Self::InvalidShortcut { detail } => write!(f, "invalid shortcut ({detail})"),
            Self::BackendUnavailable { detail } => write!(f, "backend unavailable ({detail})"),
            Self::BackendError { detail } => write!(f, "{detail}"),
        }
    }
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

/// Maps a [`HotkeyEvent`] from [`HotkeyDaemon`] into a UI-consumable [`CoreEvent`].
///
/// - [`HotkeyAction::ToggleQuickAsk`] triggers [`CoreEvent::QuickAskTriggered`]
///   so the UI activates the window and opens/focuses Quick Ask.
/// - [`HotkeyEvent::RegistrationFailed`] surfaces an actionable warning
///   notification with fallback instructions.
/// - [`HotkeyEvent::PortalUnavailable`] is logged at `info` level without
///   emitting a repetitive startup toast on headless or unsupported desktops.
#[must_use]
pub fn hotkey_event_to_core_event(event: HotkeyEvent) -> Option<CoreEvent> {
    match event {
        HotkeyEvent::Triggered {
            id,
            action,
            shortcut,
            backend,
            timestamp_ms,
        } => {
            tracing::debug!(
                id = %id,
                action = ?action,
                shortcut = %shortcut,
                backend = %backend,
                timestamp_ms = ?timestamp_ms,
                "global hotkey triggered"
            );
            match action {
                HotkeyAction::ToggleQuickAsk => Some(CoreEvent::QuickAskTriggered),
                HotkeyAction::FocusMainWindow
                | HotkeyAction::NewConversation
                | HotkeyAction::Custom(_) => None,
            }
        }
        HotkeyEvent::RegistrationFailed {
            id,
            shortcut,
            reason,
            fallback_instructions,
        } => {
            tracing::warn!(
                id = %id,
                shortcut = %shortcut,
                reason = %reason,
                "global hotkey registration failed"
            );
            Some(CoreEvent::Notification {
                level: NotificationLevel::Warning,
                title: "Global Hotkey Unavailable".to_owned(),
                message: format!(
                    "Could not register global shortcut {shortcut} for '{id}': {reason}. {fallback_instructions}"
                ),
            })
        }
        HotkeyEvent::PortalUnavailable {
            backend,
            reason,
            fallback_instructions,
        } => {
            tracing::info!(
                backend = %backend,
                reason = %reason,
                fallback = %fallback_instructions,
                "global hotkey backend unavailable; falling back to in-app shortcut"
            );
            None
        }
    }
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
    /// Creates a new [`HotkeyDaemon`] wrapping `backend` and delivering events
    /// into a pre-created [`HotkeyEventSink`].
    #[must_use]
    pub fn with_sink(backend: Box<dyn HotkeyBackend>, sink: HotkeyEventSink) -> Self {
        Self {
            backend,
            sink,
            state: DaemonState::Idle,
            bindings: BTreeMap::new(),
            shortcut_index: BTreeMap::new(),
        }
    }

    /// Creates a new [`HotkeyDaemon`] wrapping `backend` and returns its
    /// non-blocking [`HotkeyEvent`] receiver.
    #[must_use]
    pub fn new(backend: Box<dyn HotkeyBackend>) -> (Self, mpsc::UnboundedReceiver<HotkeyEvent>) {
        let (sink, rx) = HotkeyEventSink::channel();
        (Self::with_sink(backend, sink), rx)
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

    /// Snapshots the daemon's current lifecycle state, backend, and active binding
    /// for `shortcut_id` into a serializable [`shale_core::GlobalHotkeyStatus`]
    /// suitable for Settings UI diagnostics.
    #[must_use]
    pub fn status_snapshot(
        &self,
        shortcut_id: &str,
        fallback_shortcut: &str,
    ) -> shale_core::GlobalHotkeyStatus {
        let binding = self.bindings.get(shortcut_id);
        let shortcut = binding
            .map(|b| b.effective.format_for_platform(self.backend.platform()))
            .unwrap_or_else(|| {
                parse_shortcut(fallback_shortcut)
                    .map(|s| s.format_for_platform(self.backend.platform()))
                    .unwrap_or_else(|_| fallback_shortcut.to_owned())
            });
        let portal_trigger_description = binding.and_then(|b| b.portal_trigger_description.clone());

        match &self.state {
            DaemonState::Idle | DaemonState::Stopped => shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::Inactive,
                backend: self.backend.kind().to_string(),
                shortcut,
                portal_trigger_description,
                diagnostic: Some("Global hotkey daemon is not running.".to_owned()),
                fallback_instructions: None,
            },
            DaemonState::Running { backend } => {
                if binding.is_some() {
                    shale_core::GlobalHotkeyStatus {
                        state: shale_core::GlobalHotkeyState::Active,
                        backend: backend.to_string(),
                        shortcut,
                        portal_trigger_description,
                        diagnostic: None,
                        fallback_instructions: None,
                    }
                } else {
                    shale_core::GlobalHotkeyStatus {
                        state: shale_core::GlobalHotkeyState::Inactive,
                        backend: backend.to_string(),
                        shortcut,
                        portal_trigger_description: None,
                        diagnostic: Some(format!(
                            "Global shortcut '{shortcut_id}' is not currently bound."
                        )),
                        fallback_instructions: None,
                    }
                }
            }
            DaemonState::Degraded {
                backend,
                reason,
                fallback_instructions,
            } => {
                let state = if reason.to_ascii_lowercase().contains("permission")
                    || reason.to_ascii_lowercase().contains("accessibility")
                {
                    shale_core::GlobalHotkeyState::PermissionDenied
                } else {
                    shale_core::GlobalHotkeyState::Degraded
                };
                shale_core::GlobalHotkeyStatus {
                    state,
                    backend: backend.to_string(),
                    shortcut,
                    portal_trigger_description,
                    diagnostic: Some(reason.clone()),
                    fallback_instructions: Some(fallback_instructions.clone()),
                }
            }
        }
    }

    /// Parses, validates, and registers or rebinds the Quick Ask global shortcut
    /// on this live [`HotkeyDaemon`], returning an honest status snapshot reflecting
    /// the actual registration outcome.
    pub fn apply_quick_ask_shortcut(
        &mut self,
        shortcut_str: &str,
    ) -> shale_core::GlobalHotkeyStatus {
        let platform = self.backend.platform();
        let backend_name = self.backend.kind().to_string();

        let parsed = match parse_shortcut(shortcut_str) {
            Ok(shortcut) => shortcut,
            Err(parse_err) => {
                return shale_core::GlobalHotkeyStatus {
                    state: shale_core::GlobalHotkeyState::Error,
                    backend: backend_name,
                    shortcut: shortcut_str.to_owned(),
                    portal_trigger_description: None,
                    diagnostic: Some(format!("Invalid shortcut: {parse_err}")),
                    fallback_instructions: Some(
                        "Choose a shortcut with at least one modifier key (e.g. Ctrl+Shift+Space or Alt+Space) or a function key (F1-F12)."
                            .to_owned(),
                    ),
                };
            }
        };

        let formatted_shortcut = parsed.format_for_platform(platform);
        if let Err(validation_err) = parsed.validate_for_global_registration(platform) {
            return shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::Error,
                backend: backend_name,
                shortcut: formatted_shortcut,
                portal_trigger_description: None,
                diagnostic: Some(validation_err.to_string()),
                fallback_instructions: Some(conflict_fallback_instructions(platform, parsed)),
            };
        }

        let outcome = if self.bindings.contains_key(QUICK_ASK_SHORTCUT_ID) {
            self.rebind(QUICK_ASK_SHORTCUT_ID, parsed)
        } else {
            self.register(ShortcutBinding::new(
                QUICK_ASK_SHORTCUT_ID,
                HotkeyAction::ToggleQuickAsk,
                parsed,
                HotkeyAction::ToggleQuickAsk.default_description(),
            ))
        };

        match outcome {
            Ok(_) => self.status_snapshot(QUICK_ASK_SHORTCUT_ID, shortcut_str),
            Err(HotkeyError::PermissionDenied {
                backend,
                detail,
                fallback_instructions,
            }) => shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::PermissionDenied,
                backend: backend.to_string(),
                shortcut: formatted_shortcut,
                portal_trigger_description: None,
                diagnostic: Some(detail),
                fallback_instructions: Some(fallback_instructions),
            },
            Err(HotkeyError::PortalUnavailable {
                backend,
                reason,
                fallback_instructions,
            }) => {
                let state = if reason.to_ascii_lowercase().contains("permission")
                    || reason.to_ascii_lowercase().contains("accessibility")
                {
                    shale_core::GlobalHotkeyState::PermissionDenied
                } else {
                    shale_core::GlobalHotkeyState::Degraded
                };
                shale_core::GlobalHotkeyStatus {
                    state,
                    backend: backend.to_string(),
                    shortcut: formatted_shortcut,
                    portal_trigger_description: None,
                    diagnostic: Some(reason),
                    fallback_instructions: Some(fallback_instructions),
                }
            }
            Err(err) => {
                let (_, fallback) = failure_details_from_error(&err, platform, parsed);
                shale_core::GlobalHotkeyStatus {
                    state: shale_core::GlobalHotkeyState::Error,
                    backend: backend_name,
                    shortcut: formatted_shortcut,
                    portal_trigger_description: None,
                    diagnostic: Some(err.to_string()),
                    fallback_instructions: Some(fallback),
                }
            }
        }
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

    /// Starts the daemon and registers the default Quick Ask global shortcut
    /// when the backend is active.
    ///
    /// Degraded startup or registration failures are logged and emitted on the
    /// event channel without failing application startup.
    pub fn start_with_quick_ask(&mut self) -> DaemonStartOutcome {
        let outcome = self.start();
        if let DaemonStartOutcome::Active { backend } = &outcome {
            match self.register(ShortcutBinding::default_quick_ask()) {
                Ok(registered) => {
                    tracing::info!(
                        backend = %backend,
                        shortcut = %registered.effective,
                        "registered global Quick Ask hotkey"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        backend = %backend,
                        error = %err,
                        "failed to register default global Quick Ask hotkey"
                    );
                }
            }
        }
        outcome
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

enum DeferredHotkeyState {
    /// Created via [`DeferredHotkeyDaemon::pending`]; startup has not begun yet.
    Pending { sink: Option<HotkeyEventSink> },
    /// Background thread (or inline caller) is constructing the backend and
    /// running [`HotkeyDaemon::start_with_quick_ask`].
    Starting,
    /// Shutdown has been requested while startup or teardown is in flight.
    /// Transitions to [`Self::Stopped`] once teardown completes.
    ShuttingDown { outcome: Option<DaemonStartOutcome> },
    /// Startup completed; daemon is live until shut down.
    Ready {
        daemon: HotkeyDaemon,
        outcome: DaemonStartOutcome,
    },
    /// Cleanly shut down (or stopped before startup began).
    Stopped { outcome: Option<DaemonStartOutcome> },
}

struct DeferredHotkeyInner {
    state: Mutex<DeferredHotkeyState>,
    changed: Condvar,
    init_thread: Mutex<Option<thread::JoinHandle<()>>>,
}

/// Ensures [`DeferredHotkeyInner`] always settles to [`DeferredHotkeyState::Stopped`]
/// and notifies waiters even if a backend factory or shutdown call panics.
struct SettleStoppedGuard<'a> {
    inner: &'a DeferredHotkeyInner,
    armed: bool,
}

impl Drop for SettleStoppedGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(*guard, DeferredHotkeyState::Stopped { .. }) {
                *guard = DeferredHotkeyState::Stopped { outcome: None };
                self.inner.changed.notify_all();
            }
        }
    }
}

fn run_deferred_startup<F>(
    inner: &DeferredHotkeyInner,
    sink: HotkeyEventSink,
    factory: F,
) -> Option<DaemonStartOutcome>
where
    F: FnOnce() -> Box<dyn HotkeyBackend>,
{
    let mut panic_guard = SettleStoppedGuard { inner, armed: true };

    // Fast abort if shutdown was already requested before startup ran.
    {
        let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            *guard,
            DeferredHotkeyState::ShuttingDown { .. } | DeferredHotkeyState::Stopped { .. }
        ) {
            *guard = DeferredHotkeyState::Stopped { outcome: None };
            inner.changed.notify_all();
            panic_guard.armed = false;
            return None;
        }
    }

    let backend = factory();
    let mut daemon = HotkeyDaemon::with_sink(backend, sink);
    let outcome = daemon.start_with_quick_ask();

    let should_shutdown_immediately = {
        let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            DeferredHotkeyState::Starting => {
                *guard = DeferredHotkeyState::Ready {
                    daemon,
                    outcome: outcome.clone(),
                };
                inner.changed.notify_all();
                panic_guard.armed = false;
                return Some(outcome);
            }
            DeferredHotkeyState::ShuttingDown { .. } | DeferredHotkeyState::Stopped { .. } => {
                *guard = DeferredHotkeyState::ShuttingDown {
                    outcome: Some(outcome.clone()),
                };
                true
            }
            DeferredHotkeyState::Pending { .. } | DeferredHotkeyState::Ready { .. } => true,
        }
    };

    if should_shutdown_immediately {
        if let Err(err) = daemon.shutdown() {
            tracing::warn!(
                error = %err,
                "deferred global hotkey daemon shutdown reported an error"
            );
        }
        drop(daemon);
        let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = DeferredHotkeyState::Stopped {
            outcome: Some(outcome.clone()),
        };
        inner.changed.notify_all();
        panic_guard.armed = false;
    }

    Some(outcome)
}

/// Non-blocking lifecycle handle for [`HotkeyDaemon`] that defers backend
/// initialization and Quick Ask shortcut registration off the cold-start
/// critical path while preserving race-free shutdown and thread draining.
///
/// Mirrors the pattern of `DeferredSecretStore::spawn_probe()`:
/// - On Linux and Windows, [`Self::spawn_default`] starts backend discovery and
///   [`HotkeyDaemon::start_with_quick_ask`] on a dedicated background thread so
///   slow Wayland `xdg-desktop-portal` D-Bus calls (up to 35s), X11 grabs, or
///   Win32 `RegisterHotKey` setup never block window creation.
/// - On macOS, Carbon HIToolbox APIs are main-thread-only, so [`Self::pending`]
///   wires the event channel immediately and defers [`Self::start_default_inline`]
///   until after the first GPUI window frame renders.
/// - [`Self::request_shutdown`] stops an already-ready daemon synchronously on
///   the calling thread (preserving Carbon main-thread teardown) or marks an
///   in-flight background startup so it tears down immediately upon completion,
///   without blocking the UI thread.
pub struct DeferredHotkeyDaemon {
    inner: Arc<DeferredHotkeyInner>,
}

impl DeferredHotkeyDaemon {
    /// Spawns background initialization using [`select_default_backend`] and
    /// [`HotkeyDaemon::start_with_quick_ask`], returning immediately along with
    /// the asynchronous [`HotkeyEvent`] receiver.
    #[must_use]
    pub fn spawn_default() -> (Arc<Self>, mpsc::UnboundedReceiver<HotkeyEvent>) {
        Self::spawn_with_factory(select_default_backend)
    }

    /// Spawns background initialization running `factory` and
    /// [`HotkeyDaemon::start_with_quick_ask`] on a dedicated worker thread,
    /// returning immediately without blocking the caller.
    #[must_use]
    pub fn spawn_with_factory<F>(factory: F) -> (Arc<Self>, mpsc::UnboundedReceiver<HotkeyEvent>)
    where
        F: FnOnce() -> Box<dyn HotkeyBackend> + Send + 'static,
    {
        let (sink, rx) = HotkeyEventSink::channel();
        let inner = Arc::new(DeferredHotkeyInner {
            state: Mutex::new(DeferredHotkeyState::Starting),
            changed: Condvar::new(),
            init_thread: Mutex::new(None),
        });

        let bg = Arc::clone(&inner);
        let spawned = thread::Builder::new()
            .name("shale-hotkey-init".to_owned())
            .spawn(move || {
                let _ = run_deferred_startup(&bg, sink, factory);
            });

        match spawned {
            Ok(handle) => {
                let mut thread_guard = inner.init_thread.lock().unwrap_or_else(|e| e.into_inner());
                *thread_guard = Some(handle);
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to spawn global hotkey startup thread; running in degraded mode"
                );
                let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                *guard = DeferredHotkeyState::Stopped {
                    outcome: Some(DaemonStartOutcome::Degraded {
                        backend: BackendKind::HeadlessFallback,
                        reason: format!("failed to spawn global hotkey startup thread: {err}"),
                        fallback_instructions: generic_fallback_instructions(
                            Platform::current(),
                            BackendKind::HeadlessFallback,
                        ),
                    }),
                };
                inner.changed.notify_all();
            }
        }

        (Arc::new(Self { inner }), rx)
    }

    /// Creates a deferred handle whose [`HotkeyEvent`] channel is ready
    /// immediately, while backend initialization is deferred until
    /// [`Self::start_default_inline`] or [`Self::start_inline_with_factory`] is
    /// called (used on macOS so Carbon HIToolbox calls run on the main thread
    /// after the first GPUI frame).
    #[must_use]
    pub fn pending() -> (Arc<Self>, mpsc::UnboundedReceiver<HotkeyEvent>) {
        let (sink, rx) = HotkeyEventSink::channel();
        let inner = Arc::new(DeferredHotkeyInner {
            state: Mutex::new(DeferredHotkeyState::Pending { sink: Some(sink) }),
            changed: Condvar::new(),
            init_thread: Mutex::new(None),
        });
        (Arc::new(Self { inner }), rx)
    }

    /// Wraps an already-started [`HotkeyDaemon`] into a [`DeferredHotkeyDaemon`].
    #[must_use]
    pub fn from_started(daemon: HotkeyDaemon, outcome: DaemonStartOutcome) -> Arc<Self> {
        let inner = Arc::new(DeferredHotkeyInner {
            state: Mutex::new(DeferredHotkeyState::Ready { daemon, outcome }),
            changed: Condvar::new(),
            init_thread: Mutex::new(None),
        });
        Arc::new(Self { inner })
    }

    /// Runs default backend initialization inline on the calling thread for a
    /// [`Self::pending`] handle. Returns `None` if already started or stopped.
    pub fn start_default_inline(&self) -> Option<DaemonStartOutcome> {
        self.start_inline_with_factory(select_default_backend)
    }

    /// Runs `factory` + [`HotkeyDaemon::start_with_quick_ask`] inline on the
    /// calling thread for a [`Self::pending`] handle.
    ///
    /// If shutdown was already requested before this call, returns `None`
    /// immediately without invoking `factory`.
    pub fn start_inline_with_factory<F>(&self, factory: F) -> Option<DaemonStartOutcome>
    where
        F: FnOnce() -> Box<dyn HotkeyBackend>,
    {
        let sink = {
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            match &mut *guard {
                DeferredHotkeyState::Pending { sink } => {
                    let taken = sink.take()?;
                    *guard = DeferredHotkeyState::Starting;
                    taken
                }
                _ => return None,
            }
        };
        run_deferred_startup(&self.inner, sink, factory)
    }

    /// Non-blocking inspection of the daemon's startup outcome.
    ///
    /// Returns `Some(outcome)` once startup has completed (including after
    /// subsequent shutdown), or `None` if still starting or stopped before
    /// startup finished.
    #[must_use]
    pub fn try_outcome(&self) -> Option<DaemonStartOutcome> {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            DeferredHotkeyState::Ready { outcome, .. } => Some(outcome.clone()),
            DeferredHotkeyState::ShuttingDown { outcome }
            | DeferredHotkeyState::Stopped { outcome } => outcome.clone(),
            DeferredHotkeyState::Pending { .. } | DeferredHotkeyState::Starting => None,
        }
    }

    /// Returns `true` if startup completed and the daemon is currently live
    /// (not yet shut down).
    #[must_use]
    pub fn is_ready(&self) -> bool {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        matches!(*guard, DeferredHotkeyState::Ready { .. })
    }

    /// Returns `true` once the daemon has reached the terminal stopped state.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        matches!(*guard, DeferredHotkeyState::Stopped { .. })
    }

    /// Waits up to `timeout` for startup to settle, returning its
    /// [`DaemonStartOutcome`] if startup completed before stopping or timing out.
    #[must_use]
    pub fn wait_ready_timeout(&self, timeout: Duration) -> Option<DaemonStartOutcome> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*guard {
                DeferredHotkeyState::Ready { outcome, .. } => return Some(outcome.clone()),
                DeferredHotkeyState::Stopped { outcome } => return outcome.clone(),
                DeferredHotkeyState::Pending { .. }
                | DeferredHotkeyState::Starting
                | DeferredHotkeyState::ShuttingDown { .. } => {
                    let now = Instant::now();
                    if now >= deadline {
                        return None;
                    }
                    let (next_guard, _) = self
                        .inner
                        .changed
                        .wait_timeout(guard, deadline.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    guard = next_guard;
                }
            }
        }
    }

    /// Requests clean shutdown of the deferred hotkey daemon (idempotent).
    ///
    /// - If startup already completed (`Ready`), stops the [`HotkeyDaemon`]
    ///   synchronously on the calling thread before returning (required for
    ///   macOS Carbon HIToolbox teardown).
    /// - If startup has not begun yet (`Pending`), cancels it immediately.
    /// - If background startup is still in flight (`Starting`), marks shutdown
    ///   without blocking the caller so the background thread shuts down
    ///   immediately once `start_with_quick_ask()` returns.
    pub fn request_shutdown(&self) -> Result<(), HotkeyError> {
        let ready_daemon = {
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let current = std::mem::replace(&mut *guard, DeferredHotkeyState::Starting);
            match current {
                DeferredHotkeyState::Ready { daemon, outcome } => {
                    *guard = DeferredHotkeyState::ShuttingDown {
                        outcome: Some(outcome.clone()),
                    };
                    Some((daemon, outcome))
                }
                DeferredHotkeyState::Pending { sink } => {
                    *guard = DeferredHotkeyState::Stopped { outcome: None };
                    self.inner.changed.notify_all();
                    drop(guard);
                    drop(sink);
                    return Ok(());
                }
                DeferredHotkeyState::Starting => {
                    *guard = DeferredHotkeyState::ShuttingDown { outcome: None };
                    return Ok(());
                }
                other @ (DeferredHotkeyState::ShuttingDown { .. }
                | DeferredHotkeyState::Stopped { .. }) => {
                    *guard = other;
                    return Ok(());
                }
            }
        };

        if let Some((mut daemon, outcome)) = ready_daemon {
            let mut panic_guard = SettleStoppedGuard {
                inner: &self.inner,
                armed: true,
            };
            let res = daemon.shutdown();
            drop(daemon);
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = DeferredHotkeyState::Stopped {
                outcome: Some(outcome),
            };
            self.inner.changed.notify_all();
            panic_guard.armed = false;
            return res;
        }

        Ok(())
    }

    /// Waits up to `timeout` for shutdown to reach the stopped state and, if
    /// settled, joins the background startup thread (if any).
    ///
    /// Returns `true` if the daemon is completely stopped and joined, or
    /// `false` if `timeout` elapsed while an external backend call (such as a
    /// stalled Wayland portal prompt) was still in flight.
    #[must_use]
    pub fn wait_shutdown(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let stopped = {
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if matches!(*guard, DeferredHotkeyState::Stopped { .. }) {
                    break true;
                }
                let now = Instant::now();
                if now >= deadline {
                    break false;
                }
                let (next_guard, _) = self
                    .inner
                    .changed
                    .wait_timeout(guard, deadline.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
            }
        };

        if stopped {
            let handle = self
                .inner
                .init_thread
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(handle) = handle {
                let _ = handle.join();
            }
        }
        stopped
    }

    /// Convenience helper calling [`Self::request_shutdown`] followed by
    /// [`Self::wait_shutdown`].
    pub fn shutdown_and_wait(&self, timeout: Duration) -> Result<bool, HotkeyError> {
        let res = self.request_shutdown();
        let drained = self.wait_shutdown(timeout);
        res.map(|()| drained)
    }
}

impl fmt::Debug for DeferredHotkeyDaemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state_label = {
            let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                DeferredHotkeyState::Pending { .. } => "Pending",
                DeferredHotkeyState::Starting => "Starting",
                DeferredHotkeyState::ShuttingDown { .. } => "ShuttingDown",
                DeferredHotkeyState::Ready { .. } => "Ready",
                DeferredHotkeyState::Stopped { .. } => "Stopped",
            }
        };
        f.debug_struct("DeferredHotkeyDaemon")
            .field("state", &state_label)
            .finish()
    }
}

impl Drop for DeferredHotkeyDaemon {
    fn drop(&mut self) {
        if let Err(err) = self.request_shutdown() {
            tracing::debug!(
                error = %err,
                "error while requesting deferred hotkey daemon shutdown on drop"
            );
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

/// Incoming signal delivered asynchronously from a live `org.freedesktop.portal.GlobalShortcuts` transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalSignal {
    Activated {
        session_handle: String,
        shortcut_id: String,
        timestamp_ms: u64,
    },
    Deactivated {
        session_handle: String,
        shortcut_id: String,
    },
    ShortcutsChanged {
        session_handle: String,
        shortcuts: Vec<BoundPortalShortcut>,
    },
}

/// Thread-safe callback invoked by a live [`PortalTransport`] when D-Bus portal signals arrive.
pub type PortalSignalCallback = Arc<dyn Fn(PortalSignal) + Send + Sync>;

/// Transport hook used by [`WaylandPortalBackend`] to exchange requests with
/// `org.freedesktop.portal.GlobalShortcuts`.
pub trait PortalTransport: Send + Sync {
    /// Checks whether the XDG Desktop Portal GlobalShortcuts interface is reachable.
    fn probe(&self, env: &SessionEnv) -> BackendAvailability;

    /// Optionally attaches a callback to receive asynchronous portal signals
    /// (`Activated`, `Deactivated`, `ShortcutsChanged`).
    fn attach_signal_callback(&mut self, _callback: PortalSignalCallback) {}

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

pub use crate::portal_dbus::LinuxDbusPortalTransport;

#[derive(Debug, Default)]
struct WaylandSignalDispatchState {
    session_handle: Option<String>,
    sink: Option<HotkeyEventSink>,
    actions: BTreeMap<String, (HotkeyAction, GlobalShortcut)>,
}

/// Wayland [`HotkeyBackend`] driven by [`XdgPortalSession`] and a [`PortalTransport`].
pub struct WaylandPortalBackend {
    env: SessionEnv,
    session: XdgPortalSession,
    transport: Box<dyn PortalTransport>,
    sink: Option<HotkeyEventSink>,
    bindings: BTreeMap<String, ShortcutBinding>,
    active: BTreeMap<String, RegisteredShortcut>,
    signal_state: Arc<Mutex<WaylandSignalDispatchState>>,
}

impl WaylandPortalBackend {
    /// Creates a Wayland portal backend using the native Linux D-Bus portal transport.
    #[must_use]
    pub fn new(env: SessionEnv) -> Self {
        let transport = LinuxDbusPortalTransport::new(env.clone());
        Self::with_transport(env, Box::new(transport))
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
            signal_state: Arc::new(Mutex::new(WaylandSignalDispatchState::default())),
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

    fn sync_signal_state(&self) {
        if let Ok(mut guard) = self.signal_state.lock() {
            guard.session_handle = self.session.session_handle().map(str::to_owned);
            guard.sink = self.sink.clone();
            guard.actions.clear();
            for (id, binding) in &self.bindings {
                guard.actions.insert(
                    id.clone(),
                    (
                        binding.action.clone(),
                        binding.shortcut.normalize_for_platform(Platform::Linux),
                    ),
                );
            }
            for (id, reg) in &self.active {
                guard
                    .actions
                    .insert(id.clone(), (reg.action.clone(), reg.effective));
            }
        }
    }

    fn sync_portal_bindings(&mut self) -> Result<(), HotkeyError> {
        self.sync_signal_state();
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
        self.sync_signal_state();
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
        let signal_state = Arc::clone(&self.signal_state);
        self.transport
            .attach_signal_callback(Arc::new(move |signal| match signal {
                PortalSignal::Activated {
                    session_handle,
                    shortcut_id,
                    timestamp_ms,
                } => {
                    if let Ok(guard) = signal_state.lock()
                        && guard.session_handle.as_deref() == Some(session_handle.as_str())
                        && let Some((action, shortcut)) = guard.actions.get(&shortcut_id)
                        && let Some(event_sink) = &guard.sink
                    {
                        event_sink.emit(HotkeyEvent::Triggered {
                            id: shortcut_id,
                            action: action.clone(),
                            shortcut: *shortcut,
                            backend: BackendKind::WaylandXdgPortal,
                            timestamp_ms: Some(timestamp_ms),
                        });
                    }
                }
                PortalSignal::Deactivated { .. } => {}
                PortalSignal::ShortcutsChanged {
                    session_handle,
                    shortcuts,
                } => {
                    if let Ok(mut guard) = signal_state.lock()
                        && guard.session_handle.as_deref() == Some(session_handle.as_str())
                    {
                        for item in shortcuts {
                            if let (Some(effective), Some((_action, existing_shortcut))) =
                                (item.effective_shortcut, guard.actions.get_mut(&item.id))
                            {
                                *existing_shortcut = effective;
                            }
                        }
                    }
                }
            }));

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
        self.sync_signal_state();
        Ok(())
    }

    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        let previous = self.bindings.insert(binding.id.clone(), binding.clone());
        if let Err(err) = self.sync_portal_bindings() {
            if let Some(prev) = previous {
                self.bindings.insert(binding.id.clone(), prev);
            } else {
                self.bindings.remove(&binding.id);
            }
            self.sync_signal_state();
            return Err(err);
        }
        match self.active.get(&binding.id).cloned() {
            Some(registered) => Ok(registered),
            None => {
                if let Some(prev) = previous {
                    self.bindings.insert(binding.id.clone(), prev);
                } else {
                    self.bindings.remove(&binding.id);
                }
                self.sync_signal_state();
                Err(HotkeyError::BackendFailure {
                    backend: BackendKind::WaylandXdgPortal,
                    detail: format!(
                        "portal BindShortcuts response omitted shortcut '{}'",
                        binding.id
                    ),
                })
            }
        }
    }

    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        self.bindings.remove(id);
        self.active.remove(id);
        self.sync_signal_state();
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
        self.sync_signal_state();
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

#[cfg(target_os = "linux")]
struct X11SharedState {
    sink: HotkeyEventSink,
    grabs: BTreeMap<String, (X11KeySpec, Vec<u8>, RegisteredShortcut)>,
}

#[cfg(target_os = "linux")]
struct X11NativeState {
    conn: Arc<x11rb::rust_connection::RustConnection>,
    root: x11rb::protocol::xproto::Window,
    wakeup_window: x11rb::protocol::xproto::Window,
    min_keycode: u8,
    keysyms_per_keycode: usize,
    keysyms: Vec<u32>,
    shared: Arc<Mutex<X11SharedState>>,
    stop_flag: Arc<std::sync::atomic::AtomicBool>,
    listener_thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl X11NativeState {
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
            let normalized_mask =
                spec.modifier_mask & !(X11KeySpec::LOCK_MASK | X11KeySpec::MOD2_MASK);
            let shared = native.shared.lock().unwrap_or_else(|e| e.into_inner());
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
            match x11rb::rust_connection::RustConnection::connect(self.env.x11_display.as_deref()) {
                Ok(_) => BackendAvailability::Available,
                Err(err) => BackendAvailability::Unavailable {
                    reason: format!("unable to connect to X11 display: {err}"),
                    fallback_instructions:
                        "Bind `shale --quick-ask` in your X11 window manager (e.g. sxhkd, i3, or desktop shortcut settings), or use Ctrl+Shift+Space inside Shale.".to_owned(),
                },
            }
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
            use std::sync::atomic::{AtomicBool, Ordering};
            use x11rb::connection::Connection as _;
            use x11rb::protocol::Event;
            use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, WindowClass};
            use x11rb::rust_connection::RustConnection;

            if self.native.is_some() {
                return Ok(());
            }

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
            .map_err(x11rb::errors::ReplyError::from)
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

            self.native = Some(X11NativeState {
                conn,
                root,
                wakeup_window,
                min_keycode,
                keysyms_per_keycode: usize::from(mapping.keysyms_per_keycode),
                keysyms: mapping.keysyms,
                shared,
                stop_flag,
                listener_thread: Some(listener_thread),
            });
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
            use x11rb::connection::Connection as _;
            use x11rb::errors::ReplyError;
            use x11rb::protocol::ErrorKind;
            use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, ModMask};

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

            let effective = binding.shortcut.normalize_for_platform(Platform::Linux);
            let spec = X11KeySpec::from_shortcut(effective);
            {
                let shared = native.shared.lock().unwrap_or_else(|e| e.into_inner());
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

            let keycodes = native.keycodes_for_keysym(spec.keysym);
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
                    let grab_res = native
                        .conn
                        .grab_key(
                            false,
                            native.root,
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
                                let _ = native.conn.ungrab_key(kc, native.root, ModMask::from(mb));
                            }
                            let _ = native.conn.flush();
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
            let _ = native.conn.flush();

            let registered = RegisteredShortcut {
                id: binding.id.clone(),
                action: binding.action.clone(),
                requested: binding.shortcut,
                effective,
                description: binding.description.clone(),
                backend: BackendKind::X11,
                portal_trigger_description: None,
            };
            native
                .shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .grabs
                .insert(binding.id.clone(), (spec, keycodes, registered.clone()));
            Ok(registered)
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
            use x11rb::connection::Connection as _;
            use x11rb::protocol::xproto::{ConnectionExt as _, ModMask};

            if let Some(native) = &self.native {
                let removed = native
                    .shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .grabs
                    .remove(id);
                if let Some((spec, keycodes, _)) = removed {
                    for keycode in keycodes {
                        for &lock_mask in &spec.ignore_lock_masks {
                            let _ = native.conn.ungrab_key(
                                keycode,
                                native.root,
                                ModMask::from(spec.modifier_mask | lock_mask),
                            );
                        }
                    }
                    let _ = native.conn.flush();
                }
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
                return native
                    .shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .grabs
                    .values()
                    .map(|(_, _, r)| r.clone())
                    .collect();
            }
        }
        Vec::new()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        #[cfg(target_os = "linux")]
        {
            use std::sync::atomic::Ordering;
            use x11rb::connection::Connection as _;
            use x11rb::protocol::xproto::{
                CLIENT_MESSAGE_EVENT, ClientMessageData, ClientMessageEvent, ConnectionExt as _,
                EventMask, ModMask,
            };

            if let Some(mut native) = self.native.take() {
                let grabs: Vec<(X11KeySpec, Vec<u8>)> = {
                    let mut shared = native.shared.lock().unwrap_or_else(|e| e.into_inner());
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
                            let _ = native.conn.ungrab_key(
                                keycode,
                                native.root,
                                ModMask::from(spec.modifier_mask | lock_mask),
                            );
                        }
                    }
                }
                native.stop_flag.store(true, Ordering::Release);
                let wake_event = ClientMessageEvent {
                    response_type: CLIENT_MESSAGE_EVENT,
                    format: 32,
                    sequence: 0,
                    window: native.wakeup_window,
                    type_: 0,
                    data: ClientMessageData::from([0u32; 5]),
                };
                let _ = native.conn.send_event(
                    false,
                    native.wakeup_window,
                    EventMask::NO_EVENT,
                    wake_event,
                );
                let _ = native.conn.destroy_window(native.wakeup_window);
                let _ = native.conn.flush();
                if let Some(handle) = native.listener_thread.take() {
                    let _ = handle.join();
                }
            }
        }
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

#[cfg(target_os = "macos")]
mod macos_carbon {
    use std::collections::BTreeMap;
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex};

    use super::{
        CARBON_EVENT_NOT_HANDLED_ERR, CARBON_HOT_KEY_SIGNATURE, HotkeyEventSink, MacOsKeySpec,
        RegisteredShortcut, dispatch_macos_carbon_hotkey,
    };

    pub type OSStatus = i32;
    pub type OSType = u32;
    pub type EventTargetRef = *mut c_void;
    pub type EventHandlerRef = *mut c_void;
    pub type EventHandlerCallRef = *mut c_void;
    pub type EventRef = *mut c_void;
    pub type EventHotKeyRef = *mut c_void;
    pub type EventHandlerUPP =
        extern "C" fn(EventHandlerCallRef, EventRef, *mut c_void) -> OSStatus;

    pub const EVENT_CLASS_KEYBOARD: OSType = u32::from_be_bytes(*b"keyb");
    pub const EVENT_HOT_KEY_PRESSED: u32 = 5;
    pub const EVENT_PARAM_DIRECT_OBJECT: OSType = u32::from_be_bytes(*b"----");
    pub const TYPE_EVENT_HOT_KEY_ID: OSType = u32::from_be_bytes(*b"hkid");
    pub const HOT_KEY_SIGNATURE: OSType = CARBON_HOT_KEY_SIGNATURE;
    pub const EVENT_NOT_HANDLED_ERR: OSStatus = CARBON_EVENT_NOT_HANDLED_ERR;
    pub const EVENT_HOT_KEY_EXISTS_ERR: OSStatus = -9878;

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
        pub fn GetApplicationEventTarget() -> EventTargetRef;
        pub fn InstallEventHandler(
            in_target: EventTargetRef,
            in_handler: EventHandlerUPP,
            in_num_types: u32,
            in_list: *const EventTypeSpec,
            in_user_data: *mut c_void,
            out_ref: *mut EventHandlerRef,
        ) -> OSStatus;
        pub fn RemoveEventHandler(in_handler_ref: EventHandlerRef) -> OSStatus;
        pub fn RegisterEventHotKey(
            in_hot_key_code: u32,
            in_hot_key_modifiers: u32,
            in_hot_key_id: EventHotKeyID,
            in_target: EventTargetRef,
            in_options: u32,
            out_ref: *mut EventHotKeyRef,
        ) -> OSStatus;
        pub fn UnregisterEventHotKey(in_hot_key: EventHotKeyRef) -> OSStatus;
        pub fn GetEventParameter(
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
    pub struct SendPtr(pub *mut c_void);

    // SAFETY: Carbon handles are only mutated under `&mut MacOsBackend`.
    unsafe impl Send for SendPtr {}
    // SAFETY: Carbon handles are never dereferenced concurrently from shared refs.
    unsafe impl Sync for SendPtr {}

    pub struct MacOsCallbackState {
        pub sink: HotkeyEventSink,
        pub by_carbon_id: BTreeMap<u32, RegisteredShortcut>,
    }

    pub struct MacOsNativeState {
        pub handler_ref: SendPtr,
        pub user_data_ptr: SendPtr,
        pub shared: Arc<Mutex<MacOsCallbackState>>,
        pub next_carbon_id: u32,
        pub registered: BTreeMap<String, (u32, SendPtr, MacOsKeySpec, RegisteredShortcut)>,
    }

    pub extern "C" fn hotkey_event_handler(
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
}

/// macOS Carbon global hotkey backend adapter.
pub struct MacOsBackend {
    permission: MacOsPermissionState,
    #[cfg(target_os = "macos")]
    native: Option<macos_carbon::MacOsNativeState>,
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
            use macos_carbon::{
                EVENT_CLASS_KEYBOARD, EVENT_HOT_KEY_PRESSED, EventHandlerRef, EventTypeSpec,
                GetApplicationEventTarget, InstallEventHandler, MacOsCallbackState,
                MacOsNativeState, SendPtr, hotkey_event_handler,
            };

            if self.native.is_some() {
                return Ok(());
            }

            let shared = Arc::new(Mutex::new(MacOsCallbackState {
                sink,
                by_carbon_id: BTreeMap::new(),
            }));
            let user_data_raw = Arc::into_raw(Arc::clone(&shared)) as *mut std::ffi::c_void;
            let spec = EventTypeSpec {
                event_class: EVENT_CLASS_KEYBOARD,
                event_kind: EVENT_HOT_KEY_PRESSED,
            };
            let mut handler_ref: EventHandlerRef = std::ptr::null_mut();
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

            self.native = Some(MacOsNativeState {
                handler_ref: SendPtr(handler_ref),
                user_data_ptr: SendPtr(user_data_raw),
                shared,
                next_carbon_id: 1,
                registered: BTreeMap::new(),
            });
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
            use macos_carbon::{
                EVENT_HOT_KEY_EXISTS_ERR, EventHotKeyID, EventHotKeyRef, GetApplicationEventTarget,
                HOT_KEY_SIGNATURE, RegisterEventHotKey, SendPtr,
            };

            let Some(native) = &mut self.native else {
                return Err(HotkeyError::PortalUnavailable {
                    backend: BackendKind::MacOs,
                    reason: "macOS Carbon hotkey backend is not started".to_owned(),
                    fallback_instructions: macos_permission_guidance(),
                });
            };

            let effective = binding.shortcut.normalize_for_platform(Platform::MacOs);
            let spec = MacOsKeySpec::from_shortcut(effective);
            if let Some((existing_id, _)) = native
                .registered
                .iter()
                .find(|(_, (_, _, s, _))| *s == spec)
            {
                return Err(HotkeyError::Conflict {
                    id: binding.id.clone(),
                    shortcut: effective,
                    conflicting_id: Some(existing_id.clone()),
                    detail: "Carbon RegisterEventHotKey: shortcut already registered".to_owned(),
                });
            }

            let carbon_id = native.next_carbon_id;
            native.next_carbon_id = native.next_carbon_id.wrapping_add(1).max(1);
            let mut hotkey_ref: EventHotKeyRef = std::ptr::null_mut();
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
                return Err(HotkeyError::BackendFailure {
                    backend: BackendKind::MacOs,
                    detail: format!("Carbon RegisterEventHotKey failed with OSStatus {status}"),
                });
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
            native
                .shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .by_carbon_id
                .insert(carbon_id, entry.clone());
            native.registered.insert(
                binding.id.clone(),
                (carbon_id, SendPtr(hotkey_ref), spec, entry.clone()),
            );
            Ok(entry)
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
            if let Some(native) = &mut self.native
                && let Some((carbon_id, hotkey_ref, _, _)) = native.registered.remove(id)
            {
                native
                    .shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .by_carbon_id
                    .remove(&carbon_id);
                if !hotkey_ref.0.is_null() {
                    unsafe {
                        let _ = macos_carbon::UnregisterEventHotKey(hotkey_ref.0);
                    }
                }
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
                return native
                    .registered
                    .values()
                    .map(|(_, _, _, r)| r.clone())
                    .collect();
            }
        }
        Vec::new()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        #[cfg(target_os = "macos")]
        {
            if let Some(mut native) = self.native.take() {
                for (_, (_, hotkey_ref, _, _)) in std::mem::take(&mut native.registered) {
                    if !hotkey_ref.0.is_null() {
                        unsafe {
                            let _ = macos_carbon::UnregisterEventHotKey(hotkey_ref.0);
                        }
                    }
                }
                native
                    .shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .by_carbon_id
                    .clear();
                if !native.handler_ref.0.is_null() {
                    unsafe {
                        let _ = macos_carbon::RemoveEventHandler(native.handler_ref.0);
                    }
                }
                if !native.user_data_ptr.0.is_null() {
                    // SAFETY: Handler has been removed above, so Carbon will not
                    // invoke `hotkey_event_handler` again.
                    unsafe {
                        drop(Arc::from_raw(
                            native.user_data_ptr.0
                                as *const Mutex<macos_carbon::MacOsCallbackState>,
                        ));
                    }
                }
            }
        }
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

#[cfg(any(target_os = "windows", test))]
mod win_queue {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Mutex, mpsc as std_mpsc};

    use super::{
        BackendKind, HotkeyError, HotkeyEvent, HotkeyEventSink, RegisteredShortcut, WindowsKeySpec,
    };

    pub const ERROR_HOTKEY_ALREADY_REGISTERED: u32 = 1409;

    pub enum WinCommand {
        Register {
            cmd_seq: u64,
            atom_id: i32,
            spec: WindowsKeySpec,
            entry: RegisteredShortcut,
            reply: std_mpsc::SyncSender<Result<(), HotkeyError>>,
        },
        Unregister {
            cmd_seq: u64,
            atom_id: i32,
            reply: std_mpsc::SyncSender<()>,
        },
    }

    impl WinCommand {
        pub fn seq(&self) -> u64 {
            match self {
                Self::Register { cmd_seq, .. } | Self::Unregister { cmd_seq, .. } => *cmd_seq,
            }
        }
    }

    pub struct WindowsSharedState {
        pub sink: HotkeyEventSink,
        pub registered: BTreeMap<String, (i32, WindowsKeySpec, RegisteredShortcut)>,
        pub commands: VecDeque<WinCommand>,
        pub next_cmd_seq: u64,
    }

    impl WindowsSharedState {
        pub fn new(sink: HotkeyEventSink) -> Self {
            Self {
                sink,
                registered: BTreeMap::new(),
                commands: VecDeque::new(),
                next_cmd_seq: 1,
            }
        }
    }

    /// Enqueues a [`WinCommand`] and notifies the worker thread via `post_fn`.
    /// If `post_fn` fails (`false`), removes the exact command from the queue
    /// so it is never left orphaned for a subsequent wakeup.
    pub fn enqueue_and_post(
        shared: &Mutex<WindowsSharedState>,
        make_cmd: impl FnOnce(u64) -> WinCommand,
        post_fn: impl FnOnce() -> bool,
    ) -> bool {
        let cmd_seq = {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            let seq = guard.next_cmd_seq;
            guard.next_cmd_seq = guard.next_cmd_seq.wrapping_add(1).max(1);
            guard.commands.push_back(make_cmd(seq));
            seq
        };
        if !post_fn() {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.commands.retain(|cmd| cmd.seq() != cmd_seq);
            return false;
        }
        true
    }

    /// Drains all pending [`WinCommand`]s on the worker thread.
    ///
    /// On a successful `RegisterHotKey`, inserts `entry` into
    /// `shared.registered` immediately on the worker thread *before* sending
    /// the reply so:
    /// 1. An immediately arriving `WM_HOTKEY` can never race ahead of insertion.
    /// 2. A caller `recv_timeout` can never leak an untracked `atom_id` across
    ///    `stop()`.
    pub fn drain_commands(
        shared: &Mutex<WindowsSharedState>,
        mut register_fn: impl FnMut(i32, WindowsKeySpec) -> Result<(), u32>,
        mut unregister_fn: impl FnMut(i32),
    ) {
        loop {
            let cmd = {
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                guard.commands.pop_front()
            };
            let Some(cmd) = cmd else {
                break;
            };
            match cmd {
                WinCommand::Register {
                    cmd_seq: _,
                    atom_id,
                    spec,
                    entry,
                    reply,
                } => {
                    let result = match register_fn(atom_id, spec) {
                        Ok(()) => {
                            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                            guard
                                .registered
                                .insert(entry.id.clone(), (atom_id, spec, entry));
                            Ok(())
                        }
                        Err(err_code) => {
                            if err_code == ERROR_HOTKEY_ALREADY_REGISTERED {
                                Err(HotkeyError::Conflict {
                                    id: entry.id,
                                    shortcut: entry.effective,
                                    conflicting_id: None,
                                    detail: "ERROR_HOTKEY_ALREADY_REGISTERED (1409)".to_owned(),
                                })
                            } else {
                                Err(HotkeyError::BackendFailure {
                                    backend: BackendKind::Windows,
                                    detail: format!(
                                        "Win32 RegisterHotKey failed with error {err_code}"
                                    ),
                                })
                            }
                        }
                    };
                    let _ = reply.send(result);
                }
                WinCommand::Unregister {
                    cmd_seq: _,
                    atom_id,
                    reply,
                } => {
                    unregister_fn(atom_id);
                    let _ = reply.send(());
                }
            }
        }
    }

    pub fn dispatch_wm_hotkey(
        shared: &Mutex<WindowsSharedState>,
        atom_id: i32,
        timestamp_ms: Option<u64>,
    ) -> bool {
        let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        for (id_atom, _, registered) in guard.registered.values() {
            if *id_atom == atom_id {
                return guard.sink.emit(HotkeyEvent::Triggered {
                    id: registered.id.clone(),
                    action: registered.action.clone(),
                    shortcut: registered.effective,
                    backend: BackendKind::Windows,
                    timestamp_ms,
                });
            }
        }
        false
    }

    pub fn drain_registered_atoms(shared: &Mutex<WindowsSharedState>) -> Vec<i32> {
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        let list = guard.registered.values().map(|(a, _, _)| *a).collect();
        guard.registered.clear();
        list
    }
}

#[cfg(target_os = "windows")]
mod win32_hotkey {
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex, mpsc as std_mpsc};

    pub use super::win_queue::{
        WinCommand, WindowsSharedState, dispatch_wm_hotkey, drain_commands, drain_registered_atoms,
        enqueue_and_post,
    };

    pub const WM_QUIT: u32 = 0x0012;
    pub const WM_HOTKEY: u32 = 0x0312;
    pub const WM_APP_HOTKEY_CMD: u32 = 0x8001;
    pub const PM_NOREMOVE: u32 = 0x0000;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct Point {
        pub x: i32,
        pub y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Msg {
        pub hwnd: *mut c_void,
        pub message: u32,
        pub w_param: usize,
        pub l_param: isize,
        pub time: u32,
        pub pt: Point,
    }

    impl Default for Msg {
        fn default() -> Self {
            Self {
                hwnd: std::ptr::null_mut(),
                message: 0,
                w_param: 0,
                l_param: 0,
                time: 0,
                pt: Point::default(),
            }
        }
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn RegisterHotKey(h_wnd: *mut c_void, id: i32, fs_modifiers: u32, vk: u32) -> i32;
        pub fn UnregisterHotKey(h_wnd: *mut c_void, id: i32) -> i32;
        pub fn PeekMessageW(
            lp_msg: *mut Msg,
            h_wnd: *mut c_void,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
            w_remove_msg: u32,
        ) -> i32;
        pub fn GetMessageW(
            lp_msg: *mut Msg,
            h_wnd: *mut c_void,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
        ) -> i32;
        pub fn PostThreadMessageW(id_thread: u32, msg: u32, w_param: usize, l_param: isize) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetCurrentThreadId() -> u32;
        pub fn GetLastError() -> u32;
    }

    pub struct WindowsNativeState {
        pub thread_id: u32,
        pub shared: Arc<Mutex<WindowsSharedState>>,
        pub worker_thread: Option<std::thread::JoinHandle<()>>,
    }

    pub fn run_message_loop(
        shared: Arc<Mutex<WindowsSharedState>>,
        ready_tx: std_mpsc::SyncSender<u32>,
    ) {
        let mut msg = Msg::default();
        // Force creation of this thread's message queue before publishing thread_id.
        unsafe {
            let _ = PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
        }
        let thread_id = unsafe { GetCurrentThreadId() };
        let _ = ready_tx.send(thread_id);

        loop {
            let ret = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
            if ret <= 0 {
                break;
            }
            match msg.message {
                WM_HOTKEY => {
                    let atom_id = msg.w_param as i32;
                    let _ = dispatch_wm_hotkey(&shared, atom_id, Some(u64::from(msg.time)));
                }
                WM_APP_HOTKEY_CMD => {
                    drain_commands(
                        &shared,
                        |atom_id, spec| {
                            let ok = unsafe {
                                RegisterHotKey(
                                    std::ptr::null_mut(),
                                    atom_id,
                                    spec.mod_flags,
                                    spec.vk_code,
                                )
                            };
                            if ok != 0 {
                                Ok(())
                            } else {
                                Err(unsafe { GetLastError() })
                            }
                        },
                        |atom_id| unsafe {
                            let _ = UnregisterHotKey(std::ptr::null_mut(), atom_id);
                        },
                    );
                }
                _ => {}
            }
        }

        // Unregister any remaining hotkeys owned by this thread before exit.
        for atom_id in drain_registered_atoms(&shared) {
            unsafe {
                let _ = UnregisterHotKey(std::ptr::null_mut(), atom_id);
            }
        }
    }
}

/// Windows `RegisterHotKey` dedicated message-loop backend adapter.
pub struct WindowsBackend {
    desktop_available: bool,
    #[cfg(target_os = "windows")]
    next_atom_id: i32,
    #[cfg(target_os = "windows")]
    native: Option<win32_hotkey::WindowsNativeState>,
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
            win32_hotkey::dispatch_wm_hotkey(&native.shared, hotkey_atom_id, None)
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
            let guard = native.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.registered.get(id).map(|(atom, _, _)| *atom)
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
            use std::sync::mpsc as std_mpsc;
            use win32_hotkey::{WindowsNativeState, WindowsSharedState, run_message_loop};

            if self.native.is_some() {
                return Ok(());
            }

            let shared = Arc::new(Mutex::new(WindowsSharedState::new(sink)));
            let (ready_tx, ready_rx) = std_mpsc::sync_channel::<u32>(1);
            let worker_shared = Arc::clone(&shared);
            let worker_thread = std::thread::Builder::new()
                .name("shale-win-hotkey".to_owned())
                .spawn(move || run_message_loop(worker_shared, ready_tx))
                .map_err(|err| HotkeyError::BackendFailure {
                    backend: BackendKind::Windows,
                    detail: format!("failed to spawn Windows hotkey message thread: {err}"),
                })?;

            let thread_id = ready_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .map_err(|err| HotkeyError::BackendFailure {
                    backend: BackendKind::Windows,
                    detail: format!("Windows hotkey message thread failed to initialize: {err}"),
                })?;

            self.native = Some(WindowsNativeState {
                thread_id,
                shared,
                worker_thread: Some(worker_thread),
            });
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
            use std::sync::mpsc as std_mpsc;
            use win32_hotkey::{
                PostThreadMessageW, WM_APP_HOTKEY_CMD, WinCommand, enqueue_and_post,
            };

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

            let effective = binding.shortcut.normalize_for_platform(Platform::Windows);
            let spec = WindowsKeySpec::from_shortcut(effective);
            {
                let guard = native.shared.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((existing_id, _)) = guard.registered.iter().find(|(_, (_, s, _))| {
                    s.mod_flags == spec.mod_flags && s.vk_code == spec.vk_code
                }) {
                    return Err(HotkeyError::Conflict {
                        id: binding.id.clone(),
                        shortcut: effective,
                        conflicting_id: Some(existing_id.clone()),
                        detail: "ERROR_HOTKEY_ALREADY_REGISTERED (1409)".to_owned(),
                    });
                }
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

            let (reply_tx, reply_rx) = std_mpsc::sync_channel::<Result<(), HotkeyError>>(1);
            let thread_id = native.thread_id;
            let entry_for_worker = entry.clone();
            let posted = enqueue_and_post(
                &native.shared,
                move |cmd_seq| WinCommand::Register {
                    cmd_seq,
                    atom_id,
                    spec,
                    entry: entry_for_worker,
                    reply: reply_tx,
                },
                || unsafe { PostThreadMessageW(thread_id, WM_APP_HOTKEY_CMD, 0, 0) != 0 },
            );
            if !posted {
                return Err(HotkeyError::BackendFailure {
                    backend: BackendKind::Windows,
                    detail: "failed to post RegisterHotKey command to Windows hotkey thread"
                        .to_owned(),
                });
            }
            let outcome = reply_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .map_err(|err| HotkeyError::BackendFailure {
                    backend: BackendKind::Windows,
                    detail: format!("timed out waiting for Windows RegisterHotKey reply: {err}"),
                })?;
            outcome?;
            Ok(entry)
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
            use std::sync::mpsc as std_mpsc;
            use win32_hotkey::{
                PostThreadMessageW, WM_APP_HOTKEY_CMD, WinCommand, enqueue_and_post,
            };

            if let Some(native) = &self.native {
                let removed = native
                    .shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .registered
                    .remove(id);
                if let Some((atom_id, _, _)) = removed {
                    let (reply_tx, reply_rx) = std_mpsc::sync_channel::<()>(1);
                    let thread_id = native.thread_id;
                    let posted = enqueue_and_post(
                        &native.shared,
                        move |cmd_seq| WinCommand::Unregister {
                            cmd_seq,
                            atom_id,
                            reply: reply_tx,
                        },
                        || unsafe { PostThreadMessageW(thread_id, WM_APP_HOTKEY_CMD, 0, 0) != 0 },
                    );
                    if posted {
                        let _ = reply_rx.recv_timeout(std::time::Duration::from_secs(2));
                    }
                }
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
                return native
                    .shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .registered
                    .values()
                    .map(|(_, _, r)| r.clone())
                    .collect();
            }
        }
        Vec::new()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        #[cfg(target_os = "windows")]
        {
            use win32_hotkey::{PostThreadMessageW, WM_QUIT};

            if let Some(mut native) = self.native.take() {
                unsafe {
                    let _ = PostThreadMessageW(native.thread_id, WM_QUIT, 0, 0);
                }
                if let Some(handle) = native.worker_thread.take() {
                    let _ = handle.join();
                }
            }
        }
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

/// Probes the host's default global hotkey backend and validates `configured_shortcut`,
/// returning a diagnostic [`shale_core::GlobalHotkeyStatus`] without registering OS grabs.
#[must_use]
pub fn probe_default_hotkey_status(configured_shortcut: &str) -> shale_core::GlobalHotkeyStatus {
    let backend = select_default_backend();
    let platform = backend.platform();
    let backend_name = backend.kind().to_string();

    let parsed = parse_shortcut(configured_shortcut);
    let formatted_shortcut = parsed
        .as_ref()
        .map(|s| s.format_for_platform(platform))
        .unwrap_or_else(|_| configured_shortcut.to_owned());

    let shortcut = match parsed {
        Ok(shortcut) => shortcut,
        Err(parse_err) => {
            return shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::Error,
                backend: backend_name,
                shortcut: formatted_shortcut,
                portal_trigger_description: None,
                diagnostic: Some(format!("Invalid shortcut: {parse_err}")),
                fallback_instructions: Some(
                    "Choose a shortcut with at least one modifier key (e.g. Ctrl+Shift+Space or Alt+Space)."
                        .to_owned(),
                ),
            };
        }
    };

    if let Err(validation_err) = shortcut.validate_for_global_registration(platform) {
        return shale_core::GlobalHotkeyStatus {
            state: shale_core::GlobalHotkeyState::Error,
            backend: backend_name,
            shortcut: formatted_shortcut,
            portal_trigger_description: None,
            diagnostic: Some(validation_err.to_string()),
            fallback_instructions: Some(conflict_fallback_instructions(platform, shortcut)),
        };
    }

    match backend.availability() {
        BackendAvailability::Available => shale_core::GlobalHotkeyStatus {
            state: shale_core::GlobalHotkeyState::Inactive,
            backend: backend_name,
            shortcut: formatted_shortcut,
            portal_trigger_description: Some(shortcut.format_xdg_trigger()),
            diagnostic: Some(
                "Backend is available, but the global shortcut has not been bound yet.".to_owned(),
            ),
            fallback_instructions: None,
        },
        BackendAvailability::Unavailable {
            reason,
            fallback_instructions,
        } => {
            let state = if reason.to_ascii_lowercase().contains("permission")
                || reason.to_ascii_lowercase().contains("accessibility")
            {
                shale_core::GlobalHotkeyState::PermissionDenied
            } else {
                shale_core::GlobalHotkeyState::Degraded
            };
            shale_core::GlobalHotkeyStatus {
                state,
                backend: backend_name,
                shortcut: formatted_shortcut,
                portal_trigger_description: None,
                diagnostic: Some(reason),
                fallback_instructions: Some(fallback_instructions),
            }
        }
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, mpsc as std_mpsc};

    use super::{
        BackendKind, CARBON_EVENT_NOT_HANDLED_ERR, CARBON_HOT_KEY_SIGNATURE, CARBON_NO_ERR,
        GlobalShortcut, HotkeyAction, HotkeyError, HotkeyEvent, HotkeyEventSink, Platform,
        QUICK_ASK_SHORTCUT_ID, RegisteredShortcut, WindowsKeySpec, dispatch_macos_carbon_hotkey,
        win_queue::{
            ERROR_HOTKEY_ALREADY_REGISTERED, WinCommand, WindowsSharedState, dispatch_wm_hotkey,
            drain_commands, drain_registered_atoms, enqueue_and_post,
        },
    };

    fn sample_registered(backend: BackendKind, platform: Platform) -> RegisteredShortcut {
        let requested = GlobalShortcut::default_quick_ask();
        RegisteredShortcut {
            id: QUICK_ASK_SHORTCUT_ID.to_owned(),
            action: HotkeyAction::ToggleQuickAsk,
            requested,
            effective: requested.normalize_for_platform(platform),
            description: "Toggle Shale Quick Ask".to_owned(),
            backend,
            portal_trigger_description: None,
        }
    }

    #[test]
    fn macos_carbon_dispatch_returns_event_not_handled_for_foreign_or_unknown_hotkeys() {
        let (sink, mut rx) = HotkeyEventSink::channel();
        let mut by_carbon_id = BTreeMap::new();
        let entry = sample_registered(BackendKind::MacOs, Platform::MacOs);
        by_carbon_id.insert(42, entry.clone());

        // Foreign Carbon signature must return eventNotHandledErr (-9874) and emit nothing.
        let foreign_sig = u32::from_be_bytes(*b"OTHR");
        assert_eq!(
            dispatch_macos_carbon_hotkey(foreign_sig, 42, &by_carbon_id, &sink),
            CARBON_EVENT_NOT_HANDLED_ERR
        );
        assert!(rx.try_recv().is_err());

        // Matching Shale signature with unknown ID must also return eventNotHandledErr (-9874).
        assert_eq!(
            dispatch_macos_carbon_hotkey(CARBON_HOT_KEY_SIGNATURE, 999, &by_carbon_id, &sink),
            CARBON_EVENT_NOT_HANDLED_ERR
        );
        assert!(rx.try_recv().is_err());

        // Matching Shale signature and registered ID must return noErr (0) and emit Triggered.
        assert_eq!(
            dispatch_macos_carbon_hotkey(CARBON_HOT_KEY_SIGNATURE, 42, &by_carbon_id, &sink),
            CARBON_NO_ERR
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(HotkeyEvent::Triggered {
                id: entry.id,
                action: entry.action,
                shortcut: entry.effective,
                backend: BackendKind::MacOs,
                timestamp_ms: None,
            })
        );
    }

    #[test]
    fn windows_queue_removes_orphaned_command_when_post_fails() {
        let (sink, _rx) = HotkeyEventSink::channel();
        let shared = Mutex::new(WindowsSharedState::new(sink));
        let entry = sample_registered(BackendKind::Windows, Platform::Windows);
        let spec = WindowsKeySpec::from_shortcut(entry.effective);

        let (reply_tx, _reply_rx) = std_mpsc::sync_channel::<Result<(), HotkeyError>>(1);
        let posted = enqueue_and_post(
            &shared,
            move |cmd_seq| WinCommand::Register {
                cmd_seq,
                atom_id: 7,
                spec,
                entry,
                reply: reply_tx,
            },
            || false,
        );
        assert!(!posted);

        // Failed post must not leave an orphaned command in the queue.
        assert!(shared.lock().expect("lock").commands.is_empty());

        let mut register_calls = 0usize;
        drain_commands(
            &shared,
            |_, _| {
                register_calls += 1;
                Ok(())
            },
            |_| {},
        );
        assert_eq!(register_calls, 0);
        assert!(shared.lock().expect("lock").registered.is_empty());
    }

    #[test]
    fn windows_worker_inserts_registered_before_reply_preventing_race_and_timeout_leak() {
        let (sink, mut rx) = HotkeyEventSink::channel();
        let shared = Mutex::new(WindowsSharedState::new(sink));
        let entry = sample_registered(BackendKind::Windows, Platform::Windows);
        let spec = WindowsKeySpec::from_shortcut(entry.effective);

        // Simulate caller dropping reply_rx (e.g., recv_timeout elapsed) before worker finishes.
        let (reply_tx, reply_rx) = std_mpsc::sync_channel::<Result<(), HotkeyError>>(1);
        drop(reply_rx);

        let posted = enqueue_and_post(
            &shared,
            move |cmd_seq| WinCommand::Register {
                cmd_seq,
                atom_id: 11,
                spec,
                entry,
                reply: reply_tx,
            },
            || true,
        );
        assert!(posted);

        // Worker executes RegisterHotKey and records atom_id in shared.registered immediately.
        drain_commands(&shared, |_atom, _spec| Ok(()), |_| {});

        // Immediate WM_HOTKEY dispatch succeeds without waiting on caller thread.
        assert!(dispatch_wm_hotkey(&shared, 11, Some(1234)));
        assert!(matches!(
            rx.try_recv(),
            Ok(HotkeyEvent::Triggered {
                backend: BackendKind::Windows,
                timestamp_ms: Some(1234),
                ..
            })
        ));

        // Even though the caller dropped reply_rx (timeout), stop() still sees atom 11 for cleanup.
        assert_eq!(drain_registered_atoms(&shared), vec![11]);
    }

    #[test]
    fn windows_worker_conflict_does_not_insert_into_registered() {
        let (sink, _rx) = HotkeyEventSink::channel();
        let shared = Mutex::new(WindowsSharedState::new(sink));
        let entry = sample_registered(BackendKind::Windows, Platform::Windows);
        let spec = WindowsKeySpec::from_shortcut(entry.effective);

        let (reply_tx, reply_rx) = std_mpsc::sync_channel::<Result<(), HotkeyError>>(1);
        let posted = enqueue_and_post(
            &shared,
            move |cmd_seq| WinCommand::Register {
                cmd_seq,
                atom_id: 15,
                spec,
                entry,
                reply: reply_tx,
            },
            || true,
        );
        assert!(posted);

        drain_commands(
            &shared,
            |_atom, _spec| Err(ERROR_HOTKEY_ALREADY_REGISTERED),
            |_| {},
        );

        let reply = reply_rx.try_recv().expect("conflict reply");
        assert!(matches!(reply, Err(HotkeyError::Conflict { .. })));
        assert!(shared.lock().expect("lock").registered.is_empty());
    }

    #[test]
    fn windows_worker_unregister_and_failed_post_cleanup() {
        let (sink, _rx) = HotkeyEventSink::channel();
        let shared = Mutex::new(WindowsSharedState::new(sink));

        // Failed post for Unregister must remove the orphaned command.
        let (reply_tx, _reply_rx) = std_mpsc::sync_channel::<()>(1);
        let posted = enqueue_and_post(
            &shared,
            move |cmd_seq| WinCommand::Unregister {
                cmd_seq,
                atom_id: 21,
                reply: reply_tx,
            },
            || false,
        );
        assert!(!posted);
        assert!(shared.lock().expect("lock").commands.is_empty());

        // Successful post for Unregister invokes unregister_fn and sends reply.
        let (reply_tx, reply_rx) = std_mpsc::sync_channel::<()>(1);
        let posted = enqueue_and_post(
            &shared,
            move |cmd_seq| WinCommand::Unregister {
                cmd_seq,
                atom_id: 21,
                reply: reply_tx,
            },
            || true,
        );
        assert!(posted);

        let mut unregistered = Vec::new();
        drain_commands(&shared, |_, _| Ok(()), |atom_id| unregistered.push(atom_id));
        assert_eq!(unregistered, vec![21]);
        reply_rx.try_recv().expect("unregister reply");
    }
}
