//! Interface translations: embedded Fluent catalogs, lookup with per-key English
//! fallback, and locale-aware number, currency, and relative-time formatting.
//!
//! Catalogs are embedded with `include_str!`, so this crate still performs no
//! disk I/O. The active locale lives in
//! [`ShaleUiState`](crate::state::ShaleUiState::ui_locale); views read it once per
//! render and look messages up by key:
//!
//! ```ignore
//! let l = self.state.ui_locale();
//! div().child(l.t("new-chat"))
//! ```

mod format;
#[cfg(test)]
mod lint;

use std::borrow::Cow;
use std::sync::OnceLock;

use fluent_bundle::concurrent::FluentBundle;
use fluent_bundle::{FluentArgs, FluentResource};
use gpui_kit::{App, SharedString};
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
    // Fluent wraps arguments in invisible Unicode isolation marks by default. They
    // only matter when text of both directions is mixed, and they would otherwise
    // end up in accessibility labels.
    bundle.set_use_isolating(is_rtl(tag));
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

fn is_rtl(tag: &str) -> bool {
    gpui_kit::base::LayoutDirection::from_locale(tag).is_rtl()
}

/// Points the process-wide `gpui-kit` settings at `locale`: the language of the
/// labels its own components render, and the layout direction.
///
/// `gpui-kit` otherwise derives the direction from the operating system, which
/// would mirror its components around left-to-right text on, for example, an
/// Arabic system for which Shale has no catalog yet.
pub(crate) fn apply_component_locale(locale: UiLocale, cx: &mut App) {
    let tag = locale.tag();
    if &*gpui_kit::component::locale() != tag {
        gpui_kit::component::set_locale(tag);
    }
    gpui_kit::base::LayoutDirection::from_locale(tag).set_global(cx);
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

    #[test]
    fn catalogs_parse_and_only_use_english_keys_and_arguments() {
        let english = messages(UiLocale::En);
        assert!(!english.is_empty());
        for &locale in UiLocale::ALL {
            let tag = locale.tag();
            FluentResource::try_new(catalog_source(locale).replace("\r\n", "\n"))
                .unwrap_or_else(|(_, errors)| panic!("{tag}: {errors:?}"));
            assert_eq!(catalog(locale).locales.len(), 1, "{tag}: tag must parse");
            for (key, args) in messages(locale) {
                let expected = english
                    .get(&key)
                    .unwrap_or_else(|| panic!("{tag}: {key} does not exist in en.ftl"));
                assert_eq!(&args, expected, "{tag}: arguments of {key}");
                assert!(catalog(locale).has_message(&key), "{tag}: {key}");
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
