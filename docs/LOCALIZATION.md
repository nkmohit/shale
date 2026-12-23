# Localization

Shale's interface language follows the operating system. **Settings → General → Language** overrides it, and the choice is saved with the other preferences.

| Language | Catalog | Status |
| --- | --- | --- |
| English | `en.ftl` | Source language |
| Simplified Chinese | `zh-CN.ftl` | Machine-written, needs native review |
| Japanese | `ja.ftl` | Machine-written, needs native review |
| Spanish | `es.ftl` | Machine-written, needs native review |
| German | `de.ftl` | Machine-written, needs native review |

If the operating system lists several preferred languages, Shale uses the first one it ships. Traditional Chinese readers are not given Simplified Chinese automatically, but can choose it in Settings.

## What is translated

The title bar, sidebar, empty state, Settings navigation, Settings → General, Settings → Appearance, and the main input placeholders are translated. Amounts, decimals, percentages, and relative times on those surfaces follow the language too. Everything else is still in English.

## How it works

Catalogs are [Fluent](https://projectfluent.org) files in `crates/shale-ui/locales/`, embedded in the binary. A key that a catalog lacks is shown in English.

```rust
let l = self.state.ui_locale();
div().child(l.t("new-chat"));
l.t_with("appearance-builtin", &[("count", theme_count.into())]);
```

`shale-core` defines the shipped locales (`UiLocale`) and the saved preference (`LanguagePreference`). `shale-app` reads the operating system's languages at startup. `shale-ui` holds the catalogs and the lookup in `src/i18n/`.

## Improving a translation

Edit the catalog and run `cargo test -p shale-ui --lib i18n`. Keep every `{ $argument }` that the English message uses. Remove the notice at the top of the file once a native speaker has reviewed all of it.

## Moving a view to the catalogs

1. Add each text to `en.ftl` and look it up by key. Keep element ids as they are, because tests and focus handling use them.
2. Lower the view's number in `REMAINING_LITERALS` in `src/i18n/lint.rs`. The lint fails when a view has more hard-coded text than its number.

The lint only sees literals passed directly to calls such as `.child(…)`, `.label(…)`, and `.tooltip(…)`. It does not see text that reaches them through a variable.

## Adding a language

1. Add a variant to `UiLocale` in `crates/shale-core/src/locale.rs`. The compiler lists the matches to extend.
2. Add `locales/<tag>.ftl` and its entries in `src/i18n/mod.rs`.
3. Check the number, currency, and percentage rules in `src/i18n/format.rs`.

The layout direction of the `gpui-kit` components already follows the language. Before a right-to-left language ships, Shale's own views must move from physical styles such as `pl`, `left`, and `border_r_1` to the logical ones in `gpui_kit::base::LogicalStyledExt`.
