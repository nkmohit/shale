# Themes & Zed Theme Import

Shale ships with two flat, hairline-bordered themes—**Shale Dark** and **Shale Light**—built around a single **Shale Indigo** accent and greyscale stone surfaces. You can also import any standard [Zed](https://zed.dev/docs/themes) theme JSON file directly into Shale.

---

## Design Token Model

Theme definitions live in `shale_core::theme::ShaleThemeTokens` and are applied atomically to `gpui-kit` via `Theme::update`:

- **Colors**: Stored as 8-bit sRGBA (`RgbaColor`), parsed from `#RGB`, `#RGBA`, `#RRGGBB`, or `#RRGGBBAA` (ASCII-validated before parsing).
- **Typography (`TypographyTokens`)**: `Inter` (`14 px` prose at `1.55` line height, `13 px` UI chrome, `12 px` metadata, `11 px` uppercase labels) and `JetBrains Mono` (`13 px` code blocks, `12 px` tabular numbers for latency, throughput, token counts, and USD cost).
- **Layout (`LayoutTokens`)**: `4 px` spacing grid (`grid_unit_px = 4.0`), `8 px` card radius (`6 px` controls, `4 px` inner pills), `1 px` hairline borders (`border_width_px = 1.0`).
- **Single-accent discipline**: Shale Indigo is reserved for focus rings, primary actions, active branch paths, text selection, and the streaming caret.

---

## Built-In Palettes

### Shale Dark

Cool stone canvas with subtle blue-grey cast (`ShaleThemeTokens::shale_dark()`):

| Role (`ThemeColor`) | `ShaleThemeTokens` Field | Hex | Usage |
| --- | --- | --- | --- |
| `background` | `background` | `#0F1013` | Main chat canvas and assistant message surface |
| `sidebar` / `title_bar` | `surface` | `#131418` | Sidebar, title bar, and right Inspector |
| `sidebar_accent` | — | `#1B1D22` | Sidebar row and ghost icon hover fill |
| `secondary` | `elevated_surface` | `#1E2026` | Active rows, control backgrounds, segmented track |
| `popover` | — | `#17191D` | Detached composer card, Quick Ask, dialogs |
| `muted` | — | `#15171B` | Fenced code block background and user message band |
| `border` | `border` | `#25272E` | Primary 1 px hairline dividers and cards |
| `border_subtle` | `border_subtle` | `#1D1F25` | Inner dividers, table rows, user turn hairlines |
| `input` | — | `#2C2F37` | Input and composer borders |
| `foreground` | `text` | `#E8E9ED` | Primary prose and headings |
| `muted_foreground` | `text_muted` | `#8B8F9A` | Secondary labels and inactive navigation |
| `tertiary` | — | `#5D616C` | Timestamps, keyboard hints, empty placeholders |
| `primary` | `accent` | `#7C8CFF` | Shale Indigo: primary button, active branch, streaming caret |
| `primary_foreground` | `accent_foreground` | `#0F1013` | Text/icons rendered on `primary` |
| `text_accent` | `text_accent` | `#95A2FF` | Links and primary hover state |
| `ring` | — | `#7C8CFF99` | Keyboard focus ring (60% alpha) |
| `selection` | `selection` | `#7C8CFF33` | Text and item selection highlight (20% alpha) |
| `success` | `success` | `#4FD18B` | Connected status, approved tool calls, fastest telemetry |
| `warning` | `warning` | `#E8B04B` | Pending MCP tool approval border and badge |
| `danger` | `error` | `#F06A6A` | Errors, denied tool calls, destructive actions |
| `info` | — | `#5AB8E8` | Informational status badges |
| `scrollbar_thumb` | — | `#FFFFFF1A` | Subtle scrollbar thumb |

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
| `sidebar_accent` | — | `#EDEDEA` | Sidebar row and ghost icon hover fill |
| `secondary` | `elevated_surface` | `#E9E9E6` | Active rows, control backgrounds, segmented track |
| `popover` | — | `#FFFFFF` | Detached composer card, Quick Ask, dialogs |
| `muted` | — | `#F7F7F5` | Fenced code block background and user message band |
| `border` | `border` | `#E3E3DF` | Primary 1 px hairline dividers and cards |
| `border_subtle` | `border_subtle` | `#EDEDEA` | Inner dividers, table rows, user turn hairlines |
| `input` | — | `#D9D9D4` | Input and composer borders |
| `foreground` | `text` | `#17181C` | Primary prose and headings |
| `muted_foreground` | `text_muted` | `#63656E` | Secondary labels and inactive navigation |
| `tertiary` | — | `#9A9CA4` | Timestamps, keyboard hints, empty placeholders |
| `primary` | `accent` | `#4A55D6` | Shale Indigo (Light): primary button, active branch, caret |
| `primary_foreground` | `accent_foreground` | `#FFFFFF` | Text/icons rendered on `primary` |
| `text_accent` | `text_accent` | `#3B45C2` | Links and primary hover state |
| `ring` | — | `#4A55D680` | Keyboard focus ring (50% alpha) |
| `selection` | `selection` | `#4A55D626` | Text and item selection highlight (15% alpha) |
| `success` | `success` | `#1F8F55` | Connected status, approved tool calls, fastest telemetry |
| `warning` | `warning` | `#B7791F` | Pending MCP tool approval border and badge |
| `danger` | `error` | `#D23F3F` | Errors, denied tool calls, destructive actions |
| `info` | — | `#2B7FB8` | Informational status badges |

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

### Provider Identity Dots

Wherever a model appears (title bar pill, composer picker, message headers, Arena columns, and cost breakdown), a 6 px circular dot identifies its provider:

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

Shale parses standard Zed theme family JSON documents through `shale_core::theme::import_zed_theme_json(json: &str) -> CoreResult<Vec<ShaleThemeTokens>>`.

### How to Import in Shale

1. Open **Settings → Appearance** and click **Import Zed theme…** (or drop a Zed `.json` theme file onto the Appearance panel).
2. All themes in the JSON file's top-level `"themes"` array are imported and immediately available in the theme selector.
3. Open the **Command Palette** (`⌘K` / `Ctrl+K`), type `Theme:`, and move through entries with `↑` / `↓` to live-preview themes across the entire app; press `↵` to apply or `Esc` to revert.

### Zed-to-Shale Token Mapping

Each entry in `themes[]` starts from `ShaleThemeTokens::shale_dark()` (when `appearance` is `"dark"` or omitted) or `ShaleThemeTokens::shale_light()` (when `appearance` is `"light"`), so any missing key falls back gracefully.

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

Save the snippet below as `slate-nord.json` and import it via **Settings → Appearance → Import Zed theme…**:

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
