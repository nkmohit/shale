# Themes & Zed Theme Import

Shale ships with **six built-in themes**—two flagship flat, hairline-bordered stone themes (**Shale Dark** and **Shale Light**) and four curated community palettes (**Catppuccin Mocha**, **Gruvbox Dark**, **Tokyo Night**, and **Rosé Pine Dawn**). You can also import any standard [Zed](https://zed.dev/docs/themes) theme JSON document directly into Shale.

---

## Design Token Model

Theme definitions live in `shale_core::theme::ShaleThemeTokens` and are applied atomically to `gpui-kit` via `shale_ui::theme::apply_shale_theme` (`Theme::change` followed by a single `Theme::update`):

- **Colors (`RgbaColor`)**: Stored as 8-bit sRGBA, parsed from `#RGB`, `#RGBA`, `#RRGGBB`, or `#RRGGBBAA` (ASCII-validated before parsing). Includes WCAG 2.1 contrast utilities (`RgbaColor::relative_luminance()` and `RgbaColor::contrast_ratio()`).
- **Typography (`TypographyTokens`)**: `Inter` (`14 px` prose at `1.55` line height, `13 px` UI chrome, `12 px` metadata, `11 px` uppercase labels) and `JetBrains Mono` (`13 px` code blocks, `12 px` tabular numbers for latency, throughput, token counts, and USD cost).
- **Layout (`LayoutTokens`)**: `4 px` spacing grid (`grid_unit_px = 4.0`), `8 px` card radius (`6 px` controls, `4 px` inner pills), `1 px` hairline borders (`border_width_px = 1.0`).
- **Single-accent discipline**: In the flagship Shale palettes, Shale Indigo is reserved for focus rings, primary actions, active branch paths, text selection, and the streaming caret.

---

## Built-In Themes Overview

All six built-in themes are constructed directly on `shale_core::theme::ShaleThemeTokens`; the four community palettes are also returned together by `shale_core::theme::builtin_community_themes()`:

| Theme | Appearance | `ShaleThemeTokens` Entrypoint | Background | Surface | Text | Accent |
| --- | --- | --- | --- | --- | --- | --- |
| **Shale Dark** | Dark | `ShaleThemeTokens::shale_dark()` | `#0F1013` | `#131418` | `#E8E9ED` | `#7C8CFF` |
| **Shale Light** | Light | `ShaleThemeTokens::shale_light()` | `#FFFFFF` | `#F6F6F4` | `#17181C` | `#4A55D6` |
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
| `muted_foreground` | `text_muted` | `#8B8F9A` | Secondary labels and inactive navigation |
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
| `comment` | `#5D616C` | Italic |
| `function` | `#8FB4FF` | Regular |
| `type_name` | `#6FD3C7` | Regular |
| `number` | `#F0A46A` | Regular |
| `operator` | `#A9ADB8` | Regular |
| `constant` | `#F2C27B` | Regular |
| `variable` | `#DADCE2` | Regular |
| `punctuation` | `#7E838F` | Regular |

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
| `foreground` | `text` | `#17181C` | Primary prose and headings |
| `muted_foreground` | `text_muted` | `#63656E` | Secondary labels and inactive navigation |
| `primary` | `accent` | `#4A55D6` | Shale Indigo (Light): primary button, active branch, caret |
| `primary_foreground` | `accent_foreground` | `#FFFFFF` | Text/icons rendered on `primary` |
| `primary_hover` / `link` | `text_accent` | `#3B45C2` | Links and primary hover state |
| `ring` | *(derived)* | `#4A55D680` | Keyboard focus ring (50% alpha) |
| `selection` | `selection` | `#4A55D626` | Text and item selection highlight (15% alpha) |
| `success` | `success` | `#1F8F55` | Connected status, approved tool calls, fastest telemetry |
| `warning` | `warning` | `#B7791F` | Pending MCP tool approval border and badge |
| `danger` | `error` | `#D23F3F` | Errors, denied tool calls, destructive actions |
| `info` | *(derived)* | `#2B7FB8` | Informational status badges |

#### Shale Light Syntax Palette (`SyntaxColors`)

| Token | Hex | Style |
| --- | --- | --- |
| `keyword` | `#7046D6` | Regular |
| `string` | `#2E7D4F` | Regular |
| `comment` | `#9A9CA4` | Italic |
| `function` | `#3046C9` | Regular |
| `type_name` | `#0E7C72` | Regular |
| `number` | `#B85A1C` | Regular |
| `operator` | `#4A4D57` | Regular |
| `constant` | `#A86412` | Regular |
| `variable` | `#1E2026` | Regular |
| `punctuation` | `#6B6E78` | Regular |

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
| `text_muted` | `#A6ADC8` | `#A89984` | `#9AA5CE` | `#797593` |
| `text_accent` / `accent` | `#CBA6F7` | `#FABD2F` | `#7AA2F7` | `#286983` |
| `accent_foreground` | `#1E1E2E` | `#282828` | `#1A1B26` | `#FAF4ED` |
| `selection` | `#CBA6F733` | `#FABD2F33` | `#7AA2F733` | `#907AA926` |
| `success` | `#A6E3A1` | `#B8BB26` | `#9ECE6A` | `#286983` |
| `warning` | `#F9E2AF` | `#FE8019` | `#E0AF68` | `#EA9D34` |
| `error` | `#F38BA8` | `#FB4934` | `#F7768E` | `#B4637A` |

### Community Syntax Palettes (`SyntaxColors`)

| `SyntaxColors` Field | Catppuccin Mocha | Gruvbox Dark | Tokyo Night | Rosé Pine Dawn |
| --- | --- | --- | --- | --- |
| `keyword` | `#CBA6F7` | `#FB4934` | `#BB9AF7` | `#286983` |
| `string` | `#A6E3A1` | `#B8BB26` | `#9ECE6A` | `#B3741E` |
| `comment` *(italic)* | `#6C7086` | `#928374` | `#565F89` | `#9893A5` |
| `function` | `#89B4FA` | `#8EC07C` | `#7AA2F7` | `#B4637A` |
| `type_name` | `#F9E2AF` | `#FABD2F` | `#2AC3DE` | `#56949F` |
| `number` | `#FAB387` | `#D3869B` | `#FF9E64` | `#907AA9` |
| `operator` | `#89DCEB` | `#FE8019` | `#89DDFF` | `#797593` |
| `constant` | `#FAB387` | `#D3869B` | `#FF9E64` | `#907AA9` |
| `variable` | `#CDD6F4` | `#EBDBB2` | `#C0CAF5` | `#575279` |
| `punctuation` | `#9399B2` | `#BDAE93` | `#737AA2` | `#797593` |

---

### Provider Identity Dots

Wherever a model appears (title bar pill, composer picker, message headers, Arena columns, and cost breakdown), a 6 px circular dot (`shale_ui::theme::provider_dot_color`) identifies its provider:

| Provider | Hex (Dark) | Hex (Light) |
| --- | --- | --- |
| OpenAI | `#10A37F` | `#10A37F` |
| Anthropic | `#D97757` | `#D97757` |
| Google Gemini | `#4C8DF6` | `#4C8DF6` |
| OpenRouter | `#9B7BFF` | `#9B7BFF` |
| Ollama | `#E8E9ED` | `#17181C` |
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

Each entry in `themes[]` starts from `ShaleThemeTokens::shale_dark()` (when `appearance` is `"dark"` or omitted) or `ShaleThemeTokens::shale_light()` (when `appearance` is `"light"`), so any missing key falls back gracefully. Unsupported `appearance` values or malformed/non-ASCII color strings return a typed `CoreError` without panicking.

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
