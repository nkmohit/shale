//! Platform-independent keyboard key codes and canonical/XKB/GPUI token mappings.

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
