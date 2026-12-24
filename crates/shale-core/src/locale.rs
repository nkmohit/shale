//! Interface languages.
//!
//! The message catalogs themselves live in `shale-ui`.

use serde::{Deserialize, Serialize};

/// A language the interface ships a message catalog for.
///
/// It is stored in `AppPreferences` as its BCP 47 tag. A tag that this version does
/// not ship reads as English, so that one unknown value written by a newer version
/// never makes the whole preferences document unreadable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum UiLocale {
    /// English: the source language, the default on every computer, and the
    /// fallback for untranslated messages.
    #[default]
    En,
    /// Simplified Chinese.
    ZhCn,
    /// Japanese.
    Ja,
    /// Spanish.
    Es,
    /// German.
    De,
}

impl UiLocale {
    /// Every shipped locale, in the order the language picker lists them.
    pub const ALL: &'static [Self] = &[Self::En, Self::ZhCn, Self::Ja, Self::Es, Self::De];

    /// BCP 47 tag of this locale (e.g. `"zh-CN"`).
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhCn => "zh-CN",
            Self::Ja => "ja",
            Self::Es => "es",
            Self::De => "de",
        }
    }

    /// Name of the language in the language itself, so that a reader can find
    /// their own language whatever the interface currently displays.
    #[must_use]
    pub const fn native_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::ZhCn => "简体中文",
            Self::Ja => "日本語",
            Self::Es => "Español",
            Self::De => "Deutsch",
        }
    }

    /// Whether a native speaker has checked the whole catalog. Settings marks the
    /// languages for which this is `false`.
    #[must_use]
    pub const fn is_reviewed(self) -> bool {
        match self {
            Self::En => true,
            Self::ZhCn | Self::Ja | Self::Es | Self::De => false,
        }
    }
}

impl From<String> for UiLocale {
    fn from(raw: String) -> Self {
        Self::ALL
            .iter()
            .copied()
            .find(|locale| locale.tag().eq_ignore_ascii_case(raw.trim()))
            .unwrap_or_default()
    }
}

impl From<UiLocale> for String {
    fn from(locale: UiLocale) -> Self {
        locale.tag().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AppPreferences;

    #[test]
    fn language_round_trips_and_tolerates_missing_or_unknown_values() {
        for &language in UiLocale::ALL {
            let prefs = AppPreferences {
                language,
                ..AppPreferences::default()
            };
            let json = serde_json::to_string(&prefs).expect("serialize");
            let decoded: AppPreferences = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded.language, language);
        }
        // Preferences saved before this field existed.
        let old: AppPreferences = serde_json::from_str("{}").expect("deserialize");
        assert_eq!(old.language, UiLocale::En);
        // Preferences saved by a version that ships more languages.
        let newer: AppPreferences =
            serde_json::from_str(r#"{"language":"pt-BR","compact_density":true}"#)
                .expect("an unknown language must not discard the other preferences");
        assert_eq!(newer.language, UiLocale::En);
        assert!(newer.compact_density);
    }
}
