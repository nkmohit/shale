//! Interface languages and the user's language preference.
//!
//! This module is pure: the desktop binary reads the operating system's
//! preferred languages and passes their BCP 47 tags to [`UiLocale::negotiate`].
//! The message catalogs themselves live in `shale-ui`.

use serde::{Deserialize, Serialize};

/// A language the interface ships a message catalog for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum UiLocale {
    /// English, the source language and the fallback for untranslated messages.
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

    /// Matches a BCP 47 or POSIX locale name (`de-AT`, `ja_JP.UTF-8`) to a
    /// shipped locale by language.
    ///
    /// Traditional Chinese (`zh-Hant`, `zh-TW`, `zh-HK`, `zh-MO`) returns
    /// `None`: Simplified Chinese is a different written form, not a regional
    /// variant that a Traditional reader asked for.
    #[must_use]
    pub fn from_tag(tag: &str) -> Option<Self> {
        let tag = tag.split(['.', '@']).next().unwrap_or_default();
        let mut subtags = tag.split(['-', '_']);
        let language = subtags.next()?.to_ascii_lowercase();
        match language.as_str() {
            "en" => Some(Self::En),
            "ja" => Some(Self::Ja),
            "es" => Some(Self::Es),
            "de" => Some(Self::De),
            "zh" => {
                let rest: Vec<String> = subtags.map(str::to_ascii_lowercase).collect();
                let has = |wanted: &str| rest.iter().any(|subtag| subtag == wanted);
                // An explicit script outranks the region: `zh-Hans-HK` is Simplified.
                let traditional =
                    !has("hans") && (has("hant") || has("tw") || has("hk") || has("mo"));
                (!traditional).then_some(Self::ZhCn)
            }
            _ => None,
        }
    }

    /// Picks the first shipped locale from the user's languages in order of
    /// preference, or English when none of them is shipped.
    #[must_use]
    pub fn negotiate<I, S>(preferred_tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        preferred_tags
            .into_iter()
            .find_map(|tag| Self::from_tag(tag.as_ref()))
            .unwrap_or_default()
    }
}

/// The language chosen in Settings, persisted in `AppPreferences`.
///
/// It is stored as `"system"` or a BCP 47 tag. A tag that this version does not
/// ship reads as [`Self::System`], so that one unknown value written by a newer
/// version never makes the whole preferences document unreadable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum LanguagePreference {
    /// Follow the operating system's preferred languages.
    #[default]
    System,
    /// Always use this locale.
    Fixed(UiLocale),
}

impl LanguagePreference {
    /// The locale to display, given the one negotiated from the operating system.
    #[must_use]
    pub const fn resolve(self, system: UiLocale) -> UiLocale {
        match self {
            Self::System => system,
            Self::Fixed(locale) => locale,
        }
    }

    /// Stable identifier used in storage and element ids.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Fixed(locale) => locale.tag(),
        }
    }
}

impl From<String> for LanguagePreference {
    fn from(raw: String) -> Self {
        UiLocale::from_tag(raw.trim()).map_or(Self::System, Self::Fixed)
    }
}

impl From<LanguagePreference> for String {
    fn from(preference: LanguagePreference) -> Self {
        preference.as_str().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AppPreferences;

    #[test]
    fn tags_match_by_language_and_chinese_script() {
        for (tag, expected) in [
            ("en-GB", Some(UiLocale::En)),
            ("de_AT.UTF-8", Some(UiLocale::De)),
            ("es-419", Some(UiLocale::Es)),
            ("JA", Some(UiLocale::Ja)),
            ("zh", Some(UiLocale::ZhCn)),
            ("zh-Hans-HK", Some(UiLocale::ZhCn)),
            ("zh_CN", Some(UiLocale::ZhCn)),
            ("zh-Hant-CN", None),
            ("zh-TW", None),
            ("zh-HK", None),
            ("C", None),
            ("", None),
            ("est", None),
        ] {
            assert_eq!(UiLocale::from_tag(tag), expected, "{tag}");
        }
        for &locale in UiLocale::ALL {
            assert_eq!(UiLocale::from_tag(locale.tag()), Some(locale));
        }
    }

    #[test]
    fn negotiation_takes_the_first_shipped_language() {
        assert_eq!(
            UiLocale::negotiate(["fr-FR", "zh-TW", "ja-JP", "en-US"]),
            UiLocale::Ja
        );
        assert_eq!(UiLocale::negotiate(["en-US", "de-DE"]), UiLocale::En);
        assert_eq!(UiLocale::negotiate(["fr-FR"]), UiLocale::En);
        assert_eq!(UiLocale::negotiate(Vec::<String>::new()), UiLocale::En);
    }

    #[test]
    fn preference_overrides_the_system_locale() {
        assert_eq!(
            LanguagePreference::System.resolve(UiLocale::De),
            UiLocale::De
        );
        assert_eq!(
            LanguagePreference::Fixed(UiLocale::En).resolve(UiLocale::De),
            UiLocale::En
        );
    }

    #[test]
    fn preference_round_trips_and_tolerates_missing_or_unknown_values() {
        for &locale in UiLocale::ALL {
            let prefs = AppPreferences {
                language: LanguagePreference::Fixed(locale),
                ..AppPreferences::default()
            };
            let json = serde_json::to_string(&prefs).expect("serialize");
            let decoded: AppPreferences = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded.language, prefs.language);
        }
        // Preferences saved before this field existed.
        let old: AppPreferences = serde_json::from_str("{}").expect("deserialize");
        assert_eq!(old.language, LanguagePreference::System);
        // Preferences saved by a version that ships more languages.
        let newer: AppPreferences =
            serde_json::from_str(r#"{"language":"pt-BR","compact_density":true}"#)
                .expect("an unknown language must not discard the other preferences");
        assert_eq!(newer.language, LanguagePreference::System);
        assert!(newer.compact_density);
    }
}
