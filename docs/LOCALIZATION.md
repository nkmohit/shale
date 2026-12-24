# Localization

Shale starts in English on every computer, whatever language the operating system uses. The user can choose another language under **Settings → General → Language**. The choice is saved with the other preferences and applies to all windows, including new ones.

| Language | Catalog | Status |
| --- | --- | --- |
| English | `en.ftl` | Source language |
| Simplified Chinese | `zh-CN.ftl` | Machine-written, not checked by a native speaker |
| Japanese | `ja.ftl` | Machine-written, not checked by a native speaker |
| Spanish | `es.ftl` | Machine-written, not checked by a native speaker |
| German | `de.ftl` | Machine-written, not checked by a native speaker |

Settings marks every language that no native speaker has checked.

## What is translated

- The title bar, the sidebar, and the welcome screen of a new chat
- The Settings navigation, **Settings → General**, and **Settings → Appearance**, except for settings and section headings that were added later
- The placeholders of the search, composer, Arena, Quick Ask, Command Palette, model filter, find, folder name, and rename inputs

Amounts, decimals, percentages, and relative times on those surfaces follow the language too. Everything else is in English, including the preset names on the welcome screen and error messages. Labels that `gpui-kit` components bring themselves, such as the entries of a text field's context menu, are translated by `gpui-kit`. It has no German texts, so they stay English in German.

A text about money, privacy, deleting, or permissions stays in English unless its translation is complete and unambiguous. For example, the warning that API keys are kept for this session only is not translated.

## How it works

Catalogs are [Fluent](https://projectfluent.org) files in `crates/shale-ui/locales/`, embedded in the binary. If a message cannot be read from a catalog, it is shown in English.

```rust
let l = self.state.language;
div().child(l.t("new-chat"));
l.t_with("appearance-builtin", &[("count", theme_count.into())]);
```

`shale-core` defines the shipped languages (`UiLocale`), and `AppPreferences` stores the chosen one. `shale-ui` holds the catalogs and the lookup in `src/i18n/`.

## Improving a translation

Edit the catalog and run `cargo test -p shale-ui --lib i18n`. Keep every `{ $placeholder }` that the English message uses. Once a native speaker has checked all of a catalog, remove the notice at its top, change `UiLocale::is_reviewed`, and update the table above.

## Translating more text

New text can be a plain English literal in the view, and it then stays English in every language. To translate it:

1. Replace the literal with a lookup such as `l.t("new-key")`. Keep element ids as they are, because tests and focus handling use them.
2. Add the key to `en.ftl` and to every other catalog.

The `i18n` tests fail when a catalog lacks a key that English has, when the placeholders differ, when the code uses a key that does not exist, and when a key is no longer used.

## Adding a language

1. Add a variant to `UiLocale` in `crates/shale-core/src/locale.rs`. The compiler lists the matches to extend. Add it to `UiLocale::ALL` too.
2. Add `locales/<tag>.ftl` and its entries in `src/i18n/mod.rs`.
3. Check the number, currency, and percentage rules in `src/i18n/format.rs`.

The chosen language does not change the layout direction. `gpui-kit` takes the direction from the operating system, and it also controls how Arabic, Hebrew, and other right-to-left text in messages and inputs is aligned and edited. Before a right-to-left language ships, the direction must follow that language as well, Shale's own views must move from physical styles such as `pl`, `left`, and `border_r_1` to the logical ones in `gpui_kit::base::LogicalStyledExt`, and `build_catalog` must turn on Fluent's isolation marks.
