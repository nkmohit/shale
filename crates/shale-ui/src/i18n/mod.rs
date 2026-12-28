//! Interface translations: embedded Fluent catalogs, lookup with per-key English
//! fallback, and locale-aware number, currency, and relative-time formatting.
//!
//! Catalogs are embedded with `include_str!`, so this crate still performs no
//! disk I/O. The chosen language is
//! [`ShaleUiState::language`](crate::state::ShaleUiState::language); views read it
//! once per render and look messages up by key:
//!
//! ```ignore
//! let l = self.state.language;
//! div().child(l.t("new-chat"))
//! ```

mod format;
#[cfg(test)]
mod lint;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::OnceLock;

use fluent_bundle::concurrent::FluentBundle;
use fluent_bundle::{FluentArgs, FluentResource};
use gpui_kit::{App, Global, SharedString};
use shale_core::UiLocale;

pub use fluent_bundle::FluentValue;
pub use format::LocaleFormat;

/// Fluent source of the catalog for `locale`.
const fn catalog_source(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::En => include_str!("../../locales/en.ftl"),
        UiLocale::ZhCn => include_str!("../../locales/zh-CN.ftl"),
        UiLocale::Ja => include_str!("../../locales/ja.ftl"),
        UiLocale::Es => include_str!("../../locales/es.ftl"),
        UiLocale::De => include_str!("../../locales/de.ftl"),
    }
}

/// Returns the parsed catalog for `locale`. Each one is parsed at most once, and
/// only when it is first displayed, so unused languages cost nothing at startup.
fn catalog(locale: UiLocale) -> &'static FluentBundle<FluentResource> {
    static EN: OnceLock<FluentBundle<FluentResource>> = OnceLock::new();
    static ZH_CN: OnceLock<FluentBundle<FluentResource>> = OnceLock::new();
    static JA: OnceLock<FluentBundle<FluentResource>> = OnceLock::new();
    static ES: OnceLock<FluentBundle<FluentResource>> = OnceLock::new();
    static DE: OnceLock<FluentBundle<FluentResource>> = OnceLock::new();
    let slot = match locale {
        UiLocale::En => &EN,
        UiLocale::ZhCn => &ZH_CN,
        UiLocale::Ja => &JA,
        UiLocale::Es => &ES,
        UiLocale::De => &DE,
    };
    slot.get_or_init(|| build_catalog(locale.tag(), catalog_source(locale)))
}

fn build_catalog(tag: &str, source: &str) -> FluentBundle<FluentResource> {
    // The tag selects the plural rules. The unit tests check that every tag parses.
    let mut bundle = FluentBundle::new_concurrent(tag.parse().into_iter().collect());
    // Fluent wraps arguments in invisible Unicode isolation marks by default, which
    // would end up in accessibility labels. A right-to-left catalog would need them.
    bundle.set_use_isolating(false);
    // On a syntax error Fluent still returns every message that did parse, and the
    // broken ones fall back to English. The unit tests reject broken catalogs.
    let resource = FluentResource::try_new(source.replace("\r\n", "\n")).unwrap_or_else(
        |(partial, errors)| {
            tracing::error!(locale = tag, ?errors, "message catalog has syntax errors");
            partial
        },
    );
    if let Err(errors) = bundle.add_resource(resource) {
        tracing::error!(locale = tag, ?errors, "message catalog has duplicate keys");
    }
    bundle
}

fn lookup(
    bundle: &FluentBundle<FluentResource>,
    key: &str,
    args: Option<&FluentArgs<'_>>,
) -> Option<SharedString> {
    let pattern = bundle.get_message(key)?.value()?;
    let mut errors = Vec::new();
    let text: Cow<'_, str> = bundle.format_pattern(pattern, args, &mut errors);
    if !errors.is_empty() {
        tracing::warn!(key, ?errors, "message could not be fully formatted");
    }
    Some(text.into_owned().into())
}

/// Looks `key` up in `primary`, then in `fallback`, and finally returns the key
/// itself so that a mistake is visible instead of leaving a blank control.
fn translate(
    primary: &FluentBundle<FluentResource>,
    fallback: &FluentBundle<FluentResource>,
    key: &str,
    args: Option<&FluentArgs<'_>>,
) -> SharedString {
    lookup(primary, key, args)
        .or_else(|| lookup(fallback, key, args))
        .unwrap_or_else(|| {
            tracing::warn!(key, "message key is missing from the English catalog");
            key.to_owned().into()
        })
}

/// Pre-formatted static messages (keys without `{ $... }` arguments) for `locale`,
/// built once per displayed language so `UiLocale::t` returns a cached `SharedString`
/// without repeating Fluent pattern evaluation or heap allocation on every frame.
fn static_messages(locale: UiLocale) -> &'static HashMap<String, SharedString> {
    static EN: OnceLock<HashMap<String, SharedString>> = OnceLock::new();
    static ZH_CN: OnceLock<HashMap<String, SharedString>> = OnceLock::new();
    static JA: OnceLock<HashMap<String, SharedString>> = OnceLock::new();
    static ES: OnceLock<HashMap<String, SharedString>> = OnceLock::new();
    static DE: OnceLock<HashMap<String, SharedString>> = OnceLock::new();
    let slot = match locale {
        UiLocale::En => &EN,
        UiLocale::ZhCn => &ZH_CN,
        UiLocale::Ja => &JA,
        UiLocale::Es => &ES,
        UiLocale::De => &DE,
    };
    slot.get_or_init(|| {
        let primary = catalog(locale);
        let fallback = catalog(UiLocale::En);
        let mut map = HashMap::new();
        let mut current_key: Option<&str> = None;
        let mut has_placeholder = false;
        let mut commit = |key: Option<&str>, parameterized: bool| {
            if let Some(key) = key
                && !parameterized
            {
                let value = translate(primary, fallback, key, None);
                map.insert(key.to_owned(), value);
            }
        };
        for line in catalog_source(UiLocale::En).lines() {
            if line.starts_with('#') {
                continue;
            }
            if !line.starts_with([' ', '}'])
                && let Some((key, rest)) = line.split_once(" =")
            {
                commit(current_key, has_placeholder);
                current_key = Some(key);
                has_placeholder = rest.contains('$');
            } else if current_key.is_some() && line.contains('$') {
                has_placeholder = true;
            }
        }
        commit(current_key, has_placeholder);
        map
    })
}

/// Message lookup for a [`UiLocale`].
pub trait Translate {
    /// Returns the message for `key`, falling back to English.
    #[must_use]
    fn t(self, key: &str) -> SharedString;

    /// Returns the message for `key` with `{ $name }` placeholders filled in.
    #[must_use]
    fn t_with(self, key: &str, args: &[(&'static str, FluentValue<'_>)]) -> SharedString;
}

impl Translate for UiLocale {
    fn t(self, key: &str) -> SharedString {
        if let Some(cached) = static_messages(self).get(key) {
            return cached.clone();
        }
        translate(catalog(self), catalog(Self::En), key, None)
    }

    fn t_with(self, key: &str, args: &[(&'static str, FluentValue<'_>)]) -> SharedString {
        let mut fluent_args = FluentArgs::with_capacity(args.len());
        for (name, value) in args {
            fluent_args.set(*name, value.clone());
        }
        translate(catalog(self), catalog(Self::En), key, Some(&fluent_args))
    }
}

/// The language of the whole app, once a saved or chosen one has been applied.
struct ActiveLanguage {
    active: UiLocale,
    /// The language in the stored preferences, once a window has loaded them. It differs
    /// from the active one while a choice is not saved, or could not be.
    stored: Option<UiLocale>,
}

impl Global for ActiveLanguage {}

/// The language that is displayed in the windows that are already open, or `None`
/// while no window has applied one.
pub(crate) fn active_language(cx: &App) -> Option<UiLocale> {
    cx.try_global::<ActiveLanguage>()
        .map(|language| language.active)
}

/// The language to show after a window loaded preferences that hold `stored`.
///
/// The stored language counts only when it changed. Otherwise the active one stays, because
/// a language that could not be saved must not end when another window opens.
pub(crate) fn language_after_load(stored: UiLocale, cx: &mut App) -> UiLocale {
    let known = cx.try_global::<ActiveLanguage>();
    let active = match known {
        Some(language) if language.stored == Some(stored) => language.active,
        _ => stored,
    };
    cx.set_global(ActiveLanguage {
        active,
        stored: Some(stored),
    });
    active
}

/// Makes `locale` the language of the whole app: of windows opened later, and of the
/// labels that `gpui-kit` components render themselves.
///
/// The layout direction is left alone. `gpui-kit` takes it from the operating system,
/// and it also decides how right-to-left text that the user reads and writes is
/// aligned and how the arrow keys move in it.
pub(crate) fn set_active_language(locale: UiLocale, cx: &mut App) {
    let stored = cx
        .try_global::<ActiveLanguage>()
        .and_then(|language| language.stored);
    cx.set_global(ActiveLanguage {
        active: locale,
        stored,
    });
    let tag = locale.tag();
    if &*gpui_kit::component::locale() != tag {
        gpui_kit::component::set_locale(tag);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    /// Message keys of a catalog with the names of the arguments each one uses.
    fn messages(locale: UiLocale) -> BTreeMap<String, BTreeSet<String>> {
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut current = String::new();
        for line in catalog_source(locale).lines() {
            if line.starts_with('#') {
                continue;
            }
            if !line.starts_with([' ', '}'])
                && let Some((key, _)) = line.split_once(" =")
            {
                current = key.to_owned();
                assert!(
                    out.insert(current.clone(), BTreeSet::new()).is_none(),
                    "{}: duplicate key {current}",
                    locale.tag()
                );
            }
            for rest in line.split('$').skip(1) {
                let name = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                    .collect();
                out.entry(current.clone()).or_default().insert(name);
            }
        }
        out
    }

    /// A new English text needs a translation in every catalog, or stays a literal
    /// in the view until somebody translates it.
    #[test]
    fn every_catalog_has_the_english_keys_and_placeholders() {
        let english = messages(UiLocale::En);
        assert!(!english.is_empty());
        for &locale in UiLocale::ALL {
            let tag = locale.tag();
            FluentResource::try_new(catalog_source(locale).replace("\r\n", "\n"))
                .unwrap_or_else(|(_, errors)| panic!("{tag}: {errors:?}"));
            assert_eq!(catalog(locale).locales.len(), 1, "{tag}: tag must parse");
            let translated = messages(locale);
            let missing: Vec<_> = english
                .keys()
                .filter(|key| !translated.contains_key(*key))
                .collect();
            assert!(missing.is_empty(), "{tag}.ftl lacks {missing:?}");
            for (key, placeholders) in translated {
                let expected = english
                    .get(&key)
                    .unwrap_or_else(|| panic!("{tag}: {key} does not exist in en.ftl"));
                assert_eq!(&placeholders, expected, "{tag}: placeholders of {key}");
                assert!(catalog(locale).has_message(&key), "{tag}: {key}");
            }
        }
    }

    /// The Settings navigation cuts a label off after about 136 px at 13 px text size
    /// (196 px column minus padding, icon, and gap). The test text system has no real glyph
    /// widths, so this uses an average: a full em for a Chinese or Japanese character, and a
    /// little more than half an em for a Latin one.
    #[test]
    fn settings_navigation_labels_fit_the_compact_width() {
        for &locale in UiLocale::ALL {
            for tab in crate::state::SettingsTab::ALL {
                let label = locale.t(tab.message_key());
                let width: f32 = label
                    .chars()
                    .map(|c| if c >= '\u{2e80}' { 13.0 } else { 7.2 })
                    .sum();
                assert!(
                    width <= 136.0,
                    "{}: {label:?} is about {width} px wide",
                    locale.tag()
                );
            }
        }
    }

    #[test]
    fn missing_translation_falls_back_to_english_per_key() {
        let partial = build_catalog("de", "greeting = Hallo { $name }\n");
        let english = build_catalog("en", "greeting = Hello { $name }\nbye = Bye { $name }\n");
        let mut args = FluentArgs::new();
        args.set("name", "Ada");
        let text = |key| translate(&partial, &english, key, Some(&args));
        assert_eq!(text("greeting"), "Hallo Ada");
        assert_eq!(text("bye"), "Bye Ada");
        assert_eq!(text("unknown-key"), "unknown-key");
    }

    #[test]
    fn plural_forms_follow_the_locale() {
        let online = |locale: UiLocale, count: usize| {
            locale.t_with("empty-local-online", &[("count", count.into())])
        };
        assert_eq!(
            online(UiLocale::En, 1),
            "1 local runtime online — ready to chat"
        );
        assert_eq!(
            online(UiLocale::En, 2),
            "2 local runtimes online — ready to chat"
        );
        assert!(online(UiLocale::De, 1).contains("1 lokale Laufzeit online"));
        assert!(online(UiLocale::De, 3).contains("3 lokale Laufzeiten online"));
        assert!(online(UiLocale::Ja, 1).starts_with("1 件"));
    }
}
