//! Global shortcut parsing, normalization, formatting, and OS reserved-key validation.

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use serde_json::{Value, json};

use super::{HotkeyError, KeyCode, Modifiers, Platform};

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
            modifiers: Modifiers::CMD_OR_CTRL.union(Modifiers::SHIFT),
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

pub(super) fn reserved_system_shortcut_reason(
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
