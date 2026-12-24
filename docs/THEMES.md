# Themes & Zed Theme Import

Shale ships with **eight built-in themes**: two flagship flat, hairline-bordered stone themes (**Shale Dark** and **Shale Light**), two WCAG AAA high-contrast themes (**Shale High-Contrast Dark** and **Shale High-Contrast Light**), and four curated community palettes (**Catppuccin Mocha**, **Gruvbox Dark**, **Tokyo Night**, and **Rosé Pine Dawn**). You can also import any standard [Zed](https://zed.dev/docs/themes) theme JSON document directly into Shale.

---

## Match System

**Settings → Appearance → Match System** uses one light and one dark theme and switches between them when the system does, in every open window and without a restart. The command palette has it as **Theme: Match System**.

- New profiles start with it on, with **Shale Light** and **Shale Dark**. A profile that saved its settings before this option existed keeps its theme until you turn the option on.
- While it is on, click a light or a dark theme to use it for that appearance.
- The theme button in the title bar, `⌘⇧T` / `Ctrl+Shift+T`, a theme picked in the command palette, and an imported Zed theme choose one theme and turn the option off.
- On Linux the appearance comes from the desktop portal (`org.freedesktop.appearance` `color-scheme`). Without a portal or a preference it counts as light.

---

## Design Token Model

Theme definitions live in `shale_core::theme::ShaleThemeTokens` and are applied atomically to `gpui-kit` via `shale_ui::theme::apply_shale_theme` (`Theme::change` followed by a single `Theme::update`):

- **Colors (`RgbaColor`)**: Stored as 8-bit sRGBA, parsed from `#RGB`, `#RGBA`, `#RRGGBB`, or `#RRGGBBAA` (ASCII-validated before parsing). Includes WCAG 2.1 contrast utilities (`RgbaColor::relative_luminance()` and `RgbaColor::contrast_ratio()`).
- **Typography (`TypographyTokens`)**: `Inter` (`14 px` prose at `1.55` line height, `13 px` UI chrome, `12 px` metadata, `11 px` uppercase labels) and `JetBrains Mono` (`13 px` code blocks, `12 px` tabular numbers for latency, throughput, token counts, and USD cost).
- **Layout (`LayoutTokens`)**: `4 px` spacing grid (`grid_unit_px = 4.0`), `8 px` card radius (`6 px` controls, `4 px` inner pills), `1 px` hairline borders (`border_width_px = 1.0`).
- **Single-accent discipline**: In the flagship Shale palettes, Shale Indigo is reserved for focus rings, primary actions, active branch paths, text selection, and the streaming caret.

---

## Built-In Themes Overview

All eight built-in themes are constructed directly on `shale_core::theme::ShaleThemeTokens`; the four community palettes are also returned together by `shale_core::theme::builtin_community_themes()`:

| Theme | Appearance | `ShaleThemeTokens` Entrypoint | Background | Surface | Text | Accent |
| --- | --- | --- | --- | --- | --- | --- |
| **Shale Dark** | Dark | `ShaleThemeTokens::shale_dark()` | `#0F1013` | `#131418` | `#E8E9ED` | `#7C8CFF` |
| **Shale Light** | Light | `ShaleThemeTokens::shale_light()` | `#FFFFFF` | `#F6F6F4` | `#1B1A17` | `#4A55D6` |
| **Shale High-Contrast Dark** | Dark | `ShaleThemeTokens::shale_high_contrast_dark()` | `#000000` | `#0A0B0E` | `#FFFFFF` | `#8FA8FF` |
| **Shale High-Contrast Light** | Light | `ShaleThemeTokens::shale_high_contrast_light()` | `#FFFFFF` | `#F5F6F8` | `#000000` | `#1D2CB0` |
| **Catppuccin Mocha** | Dark | `ShaleThemeTokens::catppuccin_mocha()` | `#1E1E2E` | `#181825` | `#CDD6F4` | `#CBA6F7` |
| **Gruvbox Dark** | Dark | `ShaleThemeTokens::gruvbox_dark()` | `#282828` | `#1D2021` | `#EBDBB2` | `#FABD2F` |
| **Tokyo Night** | Dark | `ShaleThemeTokens::tokyo_night()` | `#1A1B26` | `#16161E` | `#C0CAF5` | `#7AA2F7` |
| **Rosé Pine Dawn** | Light | `ShaleThemeTokens::rose_pine_dawn()` | `#FAF4ED` | `#FFFAF3` | `#575279` | `#286983` |

---

## Flagship Palettes

### Shale Dark

Cool stone canvas with subtle blue-grey cast (`ShaleThemeTokens::shale_dark()`):

| Role (`ThemeColor`) | `ShaleThemeTokens` Field | Hex | Usage |
| --- | --- | --- | --- |
| `background` | `background` | `#0F1013` | Main chat canvas and assistant message surface |
| `sidebar` / `title_bar` | `surface` | `#131418` | Sidebar, title bar, and right Inspector |
| `sidebar_accent` | *(derived)* | `#1B1D22` | Sidebar row and ghost icon hover fill |
| `secondary` | `elevated_surface` | `#1E2026` | Active rows, control backgrounds, segmented track |
| `popover` | *(derived)* | `#17191D` | Detached composer card, Quick Ask, dialogs |
| `muted` | *(derived)* | `#15171B` | Fenced code block background and user message band |
| `border` | `border` | `#25272E` | Primary 1 px hairline dividers and cards |
| `sidebar_border` | `border_subtle` | `#1D1F25` | Inner dividers, table rows, user turn hairlines |
| `input` | *(derived)* | `#2C2F37` | Input and composer borders |
| `foreground` | `text` | `#E8E9ED` | Primary prose and headings |
| `muted_foreground` | `text_muted` | `#979BA8` | Secondary labels and inactive navigation |
| `primary` | `accent` | `#7C8CFF` | Shale Indigo: primary button, active branch, streaming caret |
| `primary_foreground` | `accent_foreground` | `#0F1013` | Text/icons rendered on `primary` |
| `primary_hover` / `link` | `text_accent` | `#95A2FF` | Links and primary hover state |
| `ring` | *(derived)* | `#7C8CFF99` | Keyboard focus ring (60% alpha) |
| `selection` | `selection` | `#7C8CFF33` | Text and item selection highlight (20% alpha) |
| `success` | `success` | `#4FD18B` | Connected status, approved tool calls, fastest telemetry |
| `warning` | `warning` | `#E8B04B` | Pending MCP tool approval border and badge |
| `danger` | `error` | `#F06A6A` | Errors, denied tool calls, destructive actions |
| `info` | *(derived)* | `#5AB8E8` | Informational status badges |
| `scrollbar_thumb` | *(derived)* | `#FFFFFF1A` | Subtle scrollbar thumb |

#### Shale Dark Syntax Palette (`SyntaxColors`)

| Token | Hex | Style |
| --- | --- | --- |
| `keyword` | `#B79CFF` | Regular |
| `string` | `#9BD8A4` | Regular |
| `comment` | `#848895` | Italic |
| `function` | `#8FB4FF` | Regular |
| `type_name` | `#6FD3C7` | Regular |
| `number` | `#F0A46A` | Regular |
| `operator` | `#A9ADB8` | Regular |
| `constant` | `#F2C27B` | Regular |
| `variable` | `#DADCE2` | Regular |
| `punctuation` | `#8A8F9C` | Regular |

---

### Shale Light

Warm paper-stone chrome over a crisp white reading canvas (`ShaleThemeTokens::shale_light()`):

| Role (`ThemeColor`) | `ShaleThemeTokens` Field | Hex | Usage |
| --- | --- | --- | --- |
| `background` | `background` | `#FFFFFF` | Main chat canvas and assistant message surface |
| `sidebar` / `title_bar` | `surface` | `#F6F6F4` | Warm-neutral stone chrome for sidebar, title bar, inspector |
| `sidebar_accent` | *(derived)* | `#EDEDEA` | Sidebar row and ghost icon hover fill |
| `secondary` | `elevated_surface` | `#E9E9E6` | Active rows, control backgrounds, segmented track |
| `popover` | *(derived)* | `#FFFFFF` | Detached composer card, Quick Ask, dialogs |
| `muted` | *(derived)* | `#F7F7F5` | Fenced code block background and user message band |
| `border` | `border` | `#E3E3DF` | Primary 1 px hairline dividers and cards |
| `sidebar_border` | `border_subtle` | `#EDEDEA` | Inner dividers, table rows, user turn hairlines |
| `input` | *(derived)* | `#D9D9D4` | Input and composer borders |
| `foreground` | `text` | `#1B1A17` | Primary prose and headings |
| `muted_foreground` | `text_muted` | `#575651` | Secondary labels and inactive navigation |
| `primary` | `accent` | `#4A55D6` | Shale Indigo (Light): primary button, active branch, caret |
| `primary_foreground` | `accent_foreground` | `#FFFFFF` | Text/icons rendered on `primary` |
| `primary_hover` / `link` | `text_accent` | `#3B45C2` | Links and primary hover state |
| `ring` | *(derived)* | `#4A55D680` | Keyboard focus ring (50% alpha) |
| `selection` | `selection` | `#4A55D626` | Text and item selection highlight (15% alpha) |
| `success` | `success` | `#1A7645` | Connected status, approved tool calls, fastest telemetry |
| `warning` | `warning` | `#905C15` | Pending MCP tool approval border and badge |
| `danger` | `error` | `#BF3333` | Errors, denied tool calls, destructive actions |
| `info` | *(derived)* | `#246B9C` | Informational status badges |

#### Shale Light Syntax Palette (`SyntaxColors`)

| Token | Hex | Style |
| --- | --- | --- |
| `keyword` | `#693FCC` | Regular |
| `string` | `#287347` | Regular |
| `comment` | `#666560` | Italic |
| `function` | `#3046C9` | Regular |
| `type_name` | `#0E746A` | Regular |
| `number` | `#A64F16` | Regular |
| `operator` | `#4A4944` | Regular |
| `constant` | `#98580F` | Regular |
| `variable` | `#1B1A17` | Regular |
| `punctuation` | `#65645E` | Regular |

---

## High-Contrast Palettes

**Shale High-Contrast Dark** (`ShaleThemeTokens::shale_high_contrast_dark()`) and **Shale High-Contrast Light** (`ShaleThemeTokens::shale_high_contrast_light()`) are for readers who need stronger contrast than the flagship themes. Select either one in **Settings → Appearance** or from the Command Palette. Both target WCAG AAA for primary text:

- **Primary text**: at least `7:1` against `background`, `surface`, and `elevated_surface`.
- **Muted text and borders**: at least `4.5:1` against `background`.
- **Focus rings**: selecting either theme also turns on high-visibility focus rings.

### High-Contrast Surface & Semantic Tokens

| `ShaleThemeTokens` Field | Shale High-Contrast Dark | Shale High-Contrast Light |
| --- | --- | --- |
| `appearance` | `Dark` | `Light` |
| `background` | `#000000` | `#FFFFFF` |
| `surface` | `#0A0B0E` | `#F5F6F8` |
| `elevated_surface` | `#14161C` | `#E8EBF0` |
| `border` | `#9EA4B8` | `#4A4F5C` |
| `border_subtle` | `#787F96` | `#626878` |
| `text` | `#FFFFFF` | `#000000` |
| `text_muted` | `#C8CDD9` | `#3A3E4A` |
| `text_accent` | `#9BB2FF` | `#1A279E` |
| `accent` | `#8FA8FF` | `#1D2CB0` |
| `accent_foreground` | `#000000` | `#FFFFFF` |
| `selection` | `#8FA8FF4D` | `#1D2CB02E` |
| `success` | `#5FF2A0` | `#0E6B3A` |
| `warning` | `#FFD166` | `#8A5300` |
| `error` | `#FF7A7A` | `#B01919` |

### High-Contrast Syntax Palettes (`SyntaxColors`)

| `SyntaxColors` Field | Shale High-Contrast Dark | Shale High-Contrast Light |
| --- | --- | --- |
| `keyword` | `#D2BCFF` | `#4B1DA8` |
| `string` | `#8CF5B2` | `#0E6334` |
| `comment` *(italic)* | `#B0B6C6` | `#4A4F5C` |
| `function` | `#9BC4FF` | `#16299E` |
| `type_name` | `#76ECE0` | `#065B54` |
| `number` | `#FFBD80` | `#8C3A00` |
| `operator` | `#E0E4EE` | `#1F232B` |
| `constant` | `#FFD78A` | `#7D4300` |
| `variable` | `#FFFFFF` | `#000000` |
| `punctuation` | `#C8CDD9` | `#3A3E4A` |

---

## Curated Community Palettes

Returned together by `shale_core::theme::builtin_community_themes()` and individually via their `ShaleThemeTokens` constructors. When applied through `apply_shale_theme`, derived chrome surfaces (`sidebar_accent`, `popover`, `muted`, `input`, `ring`, `scrollbar_thumb`) are blended automatically from each palette's core tokens.

### Surface & Semantic Tokens

| `ShaleThemeTokens` Field | Catppuccin Mocha (`catppuccin_mocha()`) | Gruvbox Dark (`gruvbox_dark()`) | Tokyo Night (`tokyo_night()`) | Rosé Pine Dawn (`rose_pine_dawn()`) |
| --- | --- | --- | --- | --- |
| `appearance` | `Dark` | `Dark` | `Dark` | `Light` |
| `background` | `#1E1E2E` | `#282828` | `#1A1B26` | `#FAF4ED` |
| `surface` | `#181825` | `#1D2021` | `#16161E` | `#FFFAF3` |
| `elevated_surface` | `#313244` | `#3C3836` | `#292E42` | `#F2E9E1` |
| `border` | `#45475A` | `#504945` | `#3B4261` | `#DFDAD9` |
| `border_subtle` | `#313244` | `#3C3836` | `#24283B` | `#F4EDE8` |
| `text` | `#CDD6F4` | `#EBDBB2` | `#C0CAF5` | `#575279` |
| `text_muted` | `#A6ADC8` | `#BDAE93` | `#9AA5CE` | `#635F7A` |
| `text_accent` / `accent` | `#CBA6F7` | `#FABD2F` | `#7AA2F7` | `#286983` |
| `accent_foreground` | `#1E1E2E` | `#282828` | `#1A1B26` | `#FAF4ED` |
| `selection` | `#CBA6F733` | `#FABD2F33` | `#7AA2F733` | `#907AA926` |
| `success` | `#A6E3A1` | `#B8BB26` | `#9ECE6A` | `#286983` |
| `warning` | `#F9E2AF` | `#FE8019` | `#E0AF68` | `#935B0F` |
| `error` | `#F38BA8` | `#FC8071` | `#F7768E` | `#A14D65` |

### Community Syntax Palettes (`SyntaxColors`)

| `SyntaxColors` Field | Catppuccin Mocha | Gruvbox Dark | Tokyo Night | Rosé Pine Dawn |
| --- | --- | --- | --- | --- |
| `keyword` | `#CBA6F7` | `#FC8071` | `#BB9AF7` | `#286983` |
| `string` | `#A6E3A1` | `#B8BB26` | `#9ECE6A` | `#905D18` |
| `comment` *(italic)* | `#999DAD` | `#AEA397` | `#8F97B9` | `#6B6579` |
| `function` | `#89B4FA` | `#8EC07C` | `#7AA2F7` | `#A14D65` |
| `type_name` | `#F9E2AF` | `#FABD2F` | `#2AC3DE` | `#416F77` |
| `number` | `#FAB387` | `#D791A4` | `#FF9E64` | `#755E91` |
| `operator` | `#89DCEB` | `#FE8019` | `#89DDFF` | `#66627D` |
| `constant` | `#FAB387` | `#D791A4` | `#FF9E64` | `#755E91` |
| `variable` | `#CDD6F4` | `#EBDBB2` | `#C0CAF5` | `#575279` |
| `punctuation` | `#979DB5` | `#BDAE93` | `#959AB8` | `#66627D` |

---

### Provider Identity Dots

Wherever a model appears (title bar pill, composer picker, message headers, Arena columns, and cost breakdown), a 6 px circular dot (`shale_ui::theme::provider_dot_color`) identifies its provider:

| Provider | Hex (Dark) | Hex (Light) |
| --- | --- | --- |
| OpenAI | `#10A37F` | `#10A37F` |
| Anthropic | `#D97757` | `#D97757` |
| Google Gemini | `#4C8DF6` | `#4C8DF6` |
| OpenRouter | `#9B7BFF` | `#9B7BFF` |
| Ollama | `#E8E9ED` | `#1B1A17` |
| LM Studio | `#5AB8E8` | `#5AB8E8` |
| OpenAI-Compatible / Custom | `#8B8F9A` | `#8B8F9A` |

---

## Importing Zed Themes

Shale parses standard Zed theme family JSON documents through `shale_core::theme::import_zed_theme_json(json: &str) -> CoreResult<Vec<ShaleThemeTokens>>` (and live-applies the first variant via `shale_ui::theme::apply_zed_theme_json`).

### How to Import in Shale

1. Open **Settings → Appearance** (`⌘,` / `Ctrl+,` → **Appearance**).
2. Paste any standard Zed theme family JSON document (for example from `~/.config/zed/themes/*.json` or the Zed theme ecosystem) into the **Import Zed Theme JSON** editor.
3. Click **Apply Zed Theme** (`AppCommand::ImportZedTheme`).
4. Every variant in the file's top-level `"themes"` array is parsed, added under **Imported Zed Themes**, and the first variant is applied immediately across all surfaces and syntax blocks.

### Zed-to-Shale Token Mapping

Each entry in `themes[]` starts from `ShaleThemeTokens::shale_dark()` (when `appearance` is `"dark"`) or `ShaleThemeTokens::shale_light()` (when `appearance` is `"light"`). If `appearance` is missing, the lightness of the background decides. Any missing key falls back gracefully. Unsupported `appearance` values or malformed/non-ASCII color strings return a typed `CoreError` without panicking.

Documents above 2 MiB are rejected.

### Readability Corrections

Shale never refuses a theme because of its colors. It corrects those that could not be read, and names them in the import notification (`shale_core::import_zed_themes` returns the same report):

- Translucent backgrounds and text are flattened to the color they have when painted.
- `text`, `text_muted`, `success`, `warning` and `error` reach at least `4.5:1` on `background`, `surface` and `elevated_surface`. Syntax colors reach at least `3:1` on `background` and `surface`; those below `4.5:1` are kept, but named in the notification.
- A color that falls short is mixed toward `text` (and `text` toward black or white) only as far as needed. If a panel is so different from `background` that no text color suits both, the panel is moved toward `background`.
- `accent` and `text_accent` are saved as written. When the theme is applied, they are corrected to `4.5:1` in the same way, because Shale also uses them for links and labels.

#### UI Surface & Semantic Keys (`themes[i].style`)

| `ShaleThemeTokens` Field | Zed Style Key Priority (first non-empty wins) |
| --- | --- |
| `background` | `editor.background` → `background` |
| `surface` | `surface.background` → `panel.background` → `background` |
| `elevated_surface` | `elevated_surface.background` → `surface.background` |
| `border` | `border` |
| `border_subtle` | `border.variant` → `border.disabled` → `border` |
| `text` | `text` |
| `text_muted` | `text.muted` → `text.placeholder` |
| `text_accent` & `accent` | `text.accent` |
| `selection` | `element.selected` → `ghost_element.selected` → `players[0].selection` |
| `success` | `success` → `created` |
| `warning` | `warning` → `modified` |
| `error` | `error` → `deleted` |

#### Syntax Keys (`themes[i].style.syntax.<key>.color`)

| `SyntaxColors` Field | Zed Syntax Key Priority |
| --- | --- |
| `keyword` | `keyword` |
| `string` | `string` → `string.escape` |
| `comment` | `comment` → `comment.doc` |
| `function` | `function` → `function.method` |
| `type_name` | `type` → `constructor` |
| `number` | `number` |
| `operator` | `operator` |
| `constant` | `constant` → `boolean` |
| `variable` | `variable` → `property` |
| `punctuation` | `punctuation` → `punctuation.bracket` |

### Working Zed Theme JSON Example

Paste the snippet below into **Settings → Appearance → Import Zed Theme JSON** and click **Apply Zed Theme**:

```json
{
  "$schema": "https://zed.dev/schema/themes/v0.2.0.json",
  "name": "Slate Nord",
  "author": "Shale Examples",
  "themes": [
    {
      "name": "Slate Nord Dark",
      "appearance": "dark",
      "style": {
        "background": "#181C24",
        "editor.background": "#141820",
        "surface.background": "#1B2029",
        "elevated_surface.background": "#232936",
        "border": "#2E3646",
        "border.variant": "#242A37",
        "text": "#ECEFF4",
        "text.muted": "#9AA5B8",
        "text.accent": "#88C0D0",
        "element.selected": "#88C0D033",
        "success": "#A3BE8C",
        "warning": "#EBCB8B",
        "error": "#BF616A",
        "syntax": {
          "keyword": { "color": "#81A1C1" },
          "string": { "color": "#A3BE8C" },
          "comment": { "color": "#616E88" },
          "function": { "color": "#88C0D0" },
          "type": { "color": "#8FBCBB" },
          "number": { "color": "#B48EAD" },
          "operator": { "color": "#81A1C1" },
          "constant": { "color": "#D08770" },
          "variable": { "color": "#D8DEE9" },
          "punctuation": { "color": "#7B88A1" }
        }
      }
    }
  ]
}
```
