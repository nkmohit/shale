//! Which shortcuts Shale may register system-wide.
//!
//! A global shortcut is taken away from every other program, and also from
//! Shale's own window, before either sees the key. These rules therefore refuse
//! chords that the system or Shale itself already uses. Settings and the hotkey
//! daemon both ask [`ShortcutRules`], so they always give the same answer.

use std::error::Error;
use std::fmt;

use super::{GlobalShortcut, KeyCode, Modifiers, Platform};

const ALT: Modifiers = Modifiers::ALT;
const CTRL: Modifiers = Modifiers::CTRL;
const SHIFT: Modifiers = Modifiers::SHIFT;
const SUPER: Modifiers = Modifiers::SUPER;

/// A shortcut that works inside Shale's window, with the name of its action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InAppShortcut {
    pub shortcut: GlobalShortcut,
    pub label: String,
}

/// Why a shortcut must not be registered system-wide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutRejection {
    /// Registering it would get in the way of normal typing.
    Unsafe { reason: String },
    /// The operating system or desktop uses it.
    Reserved { reason: String },
    /// Shale uses it inside its own window.
    InApp { reason: String },
}

impl fmt::Display for ShortcutRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsafe { reason } | Self::Reserved { reason } | Self::InApp { reason } => {
                f.write_str(reason)
            }
        }
    }
}

impl Error for ShortcutRejection {}

/// The rules for global shortcuts on one platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutRules {
    platform: Platform,
    in_app: Vec<InAppShortcut>,
}

impl ShortcutRules {
    /// Creates the rules for `platform`, with no in-app shortcuts known yet.
    #[must_use]
    pub const fn for_platform(platform: Platform) -> Self {
        Self {
            platform,
            in_app: Vec::new(),
        }
    }

    /// Also refuses `in_app` shortcuts. Leave out the action that the global
    /// shortcut triggers itself, because both may use the same chord.
    #[must_use]
    pub fn with_in_app_shortcuts(mut self, in_app: Vec<InAppShortcut>) -> Self {
        self.in_app = in_app;
        self
    }

    /// Decides whether `shortcut` may be registered system-wide.
    pub fn check(&self, shortcut: GlobalShortcut) -> Result<(), ShortcutRejection> {
        let normalized = shortcut.normalize_for_platform(self.platform);
        let GlobalShortcut { modifiers, key } = normalized;
        let label = normalized.format_for_platform(self.platform);

        if !modifiers.has_primary_modifier() && !key.is_function_key() {
            return Err(ShortcutRejection::Unsafe {
                reason: format!(
                    "{label} would interfere with typing. Add {} to the shortcut",
                    match self.platform {
                        Platform::MacOs => "⌘, ⌃, or ⌥",
                        Platform::Windows => "Ctrl, Alt, or Win",
                        Platform::Linux => "Ctrl, Alt, or Super",
                    }
                ),
            });
        }
        if let Some(purpose) = reserved_purpose(normalized, self.platform) {
            return Err(ShortcutRejection::Reserved {
                reason: format!(
                    "{label} is reserved by {} for {purpose}",
                    match self.platform {
                        Platform::MacOs => "macOS",
                        Platform::Windows => "Windows",
                        Platform::Linux => "Linux desktops",
                    }
                ),
            });
        }
        if self.platform == Platform::Windows && is_alt_gr_chord(normalized) {
            return Err(ShortcutRejection::Unsafe {
                reason: "Ctrl+Alt is AltGr on many keyboard layouts and would block typing \
                         characters such as @ or €. Choose other modifiers"
                    .to_owned(),
            });
        }
        if let Some(existing) = self
            .in_app
            .iter()
            .find(|existing| existing.shortcut.normalize_for_platform(self.platform) == normalized)
        {
            return Err(ShortcutRejection::InApp {
                reason: format!(
                    "Conflicts with Shale's built-in '{}' shortcut ({label})",
                    existing.label
                ),
            });
        }
        Ok(())
    }

    /// Returns a caution about a shortcut that [`Self::check`] allows.
    #[must_use]
    pub fn warning(&self, shortcut: GlobalShortcut) -> Option<&'static str> {
        // Linux has a separate AltGr key (ISO_Level3_Shift), so this chord is
        // only a problem where something translates AltGr to Ctrl+Alt.
        let normalized = shortcut.normalize_for_platform(self.platform);
        (self.platform == Platform::Linux && is_alt_gr_chord(normalized)).then_some(
            "Ctrl+Alt can stand for AltGr, for example in remote desktop sessions, and would \
             then block typing characters such as @ or €",
        )
    }
}

/// Whether Windows cannot tell this chord from AltGr (with or without Shift)
/// and a key that types a character.
fn is_alt_gr_chord(normalized: GlobalShortcut) -> bool {
    let mut modifiers = normalized.modifiers;
    modifiers.remove(SHIFT);
    modifiers == CTRL | ALT && normalized.key.is_printable_text_key()
}

/// What `platform` uses a platform-normalized shortcut for, if it is reserved.
fn reserved_purpose(normalized: GlobalShortcut, platform: Platform) -> Option<&'static str> {
    let GlobalShortcut { modifiers, key } = normalized;
    let reserved: &[(Modifiers, KeyCode, &'static str)] = match platform {
        Platform::MacOs => &[
            (SUPER, KeyCode::Space, "Spotlight"),
            (CTRL, KeyCode::Space, "switching the input source"),
            (SUPER, KeyCode::Tab, "switching applications"),
            (SUPER, KeyCode::Q, "quitting the active application"),
            (SUPER, KeyCode::H, "hiding the active application"),
            (SUPER, KeyCode::M, "minimizing the active window"),
            (SUPER, KeyCode::W, "closing the active window"),
            (CTRL.union(SUPER), KeyCode::Q, "locking the screen"),
            (SUPER.union(SHIFT), KeyCode::Digit3, "screenshots"),
            (SUPER.union(SHIFT), KeyCode::Digit4, "screenshots"),
            (SUPER.union(SHIFT), KeyCode::Digit5, "screenshots"),
            (SUPER.union(ALT), KeyCode::Escape, "Force Quit"),
        ],
        Platform::Windows => &[
            (SUPER, KeyCode::L, "locking the screen"),
            (SUPER, KeyCode::D, "showing the desktop"),
            (SUPER, KeyCode::E, "File Explorer"),
            (SUPER, KeyCode::R, "the Run dialog"),
            (SUPER, KeyCode::Tab, "Task View"),
            (CTRL.union(ALT), KeyCode::Delete, "the security screen"),
            (ALT, KeyCode::F4, "closing the active window"),
            (ALT, KeyCode::Tab, "switching windows"),
            (CTRL.union(SHIFT), KeyCode::Escape, "Task Manager"),
        ],
        Platform::Linux => {
            if modifiers == CTRL | ALT && key.is_function_key() {
                return Some("switching virtual terminals");
            }
            &[
                (SUPER, KeyCode::L, "locking the screen"),
                (SUPER, KeyCode::Space, "switching the input source"),
                (CTRL.union(ALT), KeyCode::Delete, "logging out"),
                (CTRL.union(ALT), KeyCode::Backspace, "stopping the X server"),
                (CTRL.union(ALT), KeyCode::T, "opening a terminal"),
                (ALT, KeyCode::F4, "closing the active window"),
                (ALT, KeyCode::Tab, "switching windows"),
            ]
        }
    };
    reserved
        .iter()
        .find(|(reserved_modifiers, reserved_key, _)| {
            *reserved_modifiers == modifiers && *reserved_key == key
        })
        .map(|(_, _, purpose)| *purpose)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shortcut::parse_shortcut;

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Verdict {
        Allowed,
        Warned,
        Unsafe,
        Reserved,
        InApp,
    }
    use Verdict::{Allowed, InApp, Reserved, Unsafe, Warned};

    fn verdict(rules: &ShortcutRules, raw: &str) -> Verdict {
        let shortcut = parse_shortcut(raw).expect(raw);
        match rules.check(shortcut) {
            Ok(()) if rules.warning(shortcut).is_some() => Warned,
            Ok(()) => Allowed,
            Err(ShortcutRejection::Unsafe { .. }) => Unsafe,
            Err(ShortcutRejection::Reserved { .. }) => Reserved,
            Err(ShortcutRejection::InApp { .. }) => InApp,
        }
    }

    #[test]
    fn each_platform_has_its_own_verdicts() {
        // Shortcut, then the verdict on macOS, Windows, and Linux.
        let cases = [
            ("CmdOrCtrl+Shift+Space", Allowed, Allowed, Allowed),
            ("Ctrl+Super+K", Allowed, Allowed, Allowed),
            ("F8", Allowed, Allowed, Allowed),
            // The system refuses these two on some macOS 15 versions only, so
            // the rules leave that decision to the registration.
            ("Alt+Space", Allowed, Allowed, Allowed),
            ("Alt+Shift+K", Allowed, Allowed, Allowed),
            // Typing.
            ("Shift+A", Unsafe, Unsafe, Unsafe),
            ("Shift+Enter", Unsafe, Unsafe, Unsafe),
            ("Shift+Left", Unsafe, Unsafe, Unsafe),
            ("Shift+F9", Allowed, Allowed, Allowed),
            // AltGr.
            ("Ctrl+Alt+Q", Allowed, Unsafe, Warned),
            ("Ctrl+Alt+7", Allowed, Unsafe, Warned),
            ("Ctrl+Alt+Space", Allowed, Unsafe, Warned),
            ("Ctrl+Alt+Shift+Q", Allowed, Unsafe, Warned),
            ("Ctrl+Alt+Super+Q", Allowed, Allowed, Allowed),
            ("Ctrl+Alt+Home", Allowed, Allowed, Allowed),
            // Reserved by macOS.
            ("Super+Space", Reserved, Allowed, Reserved),
            ("Ctrl+Space", Reserved, Allowed, Allowed),
            ("Super+Tab", Reserved, Reserved, Allowed),
            ("Super+Q", Reserved, Allowed, Allowed),
            ("Super+H", Reserved, Allowed, Allowed),
            ("Super+M", Reserved, Allowed, Allowed),
            ("Super+W", Reserved, Allowed, Allowed),
            ("Ctrl+Super+Q", Reserved, Allowed, Allowed),
            ("Super+Shift+3", Reserved, Allowed, Allowed),
            ("Super+Shift+4", Reserved, Allowed, Allowed),
            ("Super+Shift+5", Reserved, Allowed, Allowed),
            ("Super+Alt+Escape", Reserved, Allowed, Allowed),
            // Reserved by Windows or Linux desktops.
            ("Super+L", Allowed, Reserved, Reserved),
            ("Super+D", Allowed, Reserved, Allowed),
            ("Super+E", Allowed, Reserved, Allowed),
            ("Super+R", Allowed, Reserved, Allowed),
            ("Ctrl+Alt+Delete", Allowed, Reserved, Reserved),
            ("Ctrl+Alt+Backspace", Allowed, Allowed, Reserved),
            ("Ctrl+Alt+T", Allowed, Unsafe, Reserved),
            ("Ctrl+Alt+F5", Allowed, Allowed, Reserved),
            ("Alt+F4", Allowed, Reserved, Reserved),
            ("Alt+Tab", Allowed, Reserved, Reserved),
            ("Ctrl+Shift+Escape", Allowed, Reserved, Allowed),
        ];
        for (raw, macos, windows, linux) in cases {
            for (platform, expected) in [
                (Platform::MacOs, macos),
                (Platform::Windows, windows),
                (Platform::Linux, linux),
            ] {
                let rules = ShortcutRules::for_platform(platform);
                assert_eq!(verdict(&rules, raw), expected, "{raw} on {platform:?}");
            }
        }
    }

    #[test]
    fn in_app_shortcuts_are_refused_by_name() {
        for platform in [Platform::MacOs, Platform::Windows, Platform::Linux] {
            let rules =
                ShortcutRules::for_platform(platform).with_in_app_shortcuts(vec![InAppShortcut {
                    shortcut: parse_shortcut("CmdOrCtrl+Shift+N").unwrap(),
                    label: "New Window".to_owned(),
                }]);
            // The chord counts, not the way it is written.
            let resolved = match platform {
                Platform::MacOs => "Super+Shift+N",
                Platform::Windows | Platform::Linux => "Ctrl+Shift+N",
            };
            for raw in ["CmdOrCtrl+Shift+N", resolved] {
                let rejection = rules.check(parse_shortcut(raw).unwrap()).unwrap_err();
                assert!(matches!(rejection, ShortcutRejection::InApp { .. }));
                assert!(rejection.to_string().contains("'New Window'"));
            }
            assert_eq!(verdict(&rules, "CmdOrCtrl+N"), Allowed);
        }
    }
}
