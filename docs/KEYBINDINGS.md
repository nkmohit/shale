# Keyboard Shortcuts

Shale is keyboard-first: every panel, mode, preset, search view, and streaming control is reachable without leaving the home row.

**Discoverability tip:** Press `⌘K` (macOS) or `Ctrl+K` (Windows/Linux) to open the **Command Palette** and fuzzy-search actions with their shortcut badges, or press `⌘,` / `Ctrl+,` and open **Settings → Keybindings** for an in-app reference.

---

## Navigation & Workspace

| Action | macOS | Windows / Linux | GPUI Action (`shale::*`) | Notes |
| --- | --- | --- | --- | --- |
| Open Command Palette | `⌘K` | `Ctrl+K` | `OpenCommandPalette` | Fuzzy search actions, conversations, models, presets, and themes |
| Toggle Quick Ask | `⌘⇧Space` | `Ctrl+Shift+Space` | `ToggleQuickAsk` | Opens floating Quick Ask overlay (or launch standalone with `shale --quick-ask`) |
| New conversation | `⌘N` | `Ctrl+N` | `NewChat` | Creates a fresh chat thread and focuses the composer |
| Toggle 4-Model Arena | `⌘⇧A` | `Ctrl+Shift+A` | `ToggleArenaMode` | Switches between Chat and side-by-side Arena mode (up to 4 concurrent models) |
| Open Settings | `⌘,` | `Ctrl+,` | `OpenSettings` | Opens the Settings workspace (Providers, MCP, Appearance, Presets, Keybindings, Usage & Cost, Data) |
| Toggle Sidebar | `⌘B` | `Ctrl+B` | `ToggleSidebar` | Shows or collapses the left conversation sidebar |
| Toggle Inspector | `⌘I` | `Ctrl+I` | `ToggleInspector` | Shows or hides the right Inspector (parameters, usage, MCP, branch map) |
| Edit & branch last prompt | `⌘E` | `Ctrl+E` | `EditAndBranch` | Loads the latest user message and its attachments into the composer to create a non-destructive sibling branch (`AppCommand::EditAndBranch`); press `Esc` to cancel. Any unsent draft is set aside and comes back after you cancel or send |
| Toggle theme | `⌘⇧T` | `Ctrl+Shift+T` | `ToggleTheme` | Toggles between Dark and Light color themes |
| Toggle performance chip | `⌘⇧P` | `Ctrl+Shift+P` | `TogglePerfChip` | Shows or hides the live RSS & FPS indicator in the title bar |
| Dismiss overlay / cancel edit | `Esc` | `Esc` | `DismissOverlay` | Closes Command Palette, Global Search, In-Chat Find, Quick Ask, cancels a pending delete confirmation, or cancels active Edit & Branch mode |

> **Exporting conversations:** Export the active thread to Markdown or lossless branched JSON from **Settings → Data & Portability** (`⌘,` / `Ctrl+,`). An existing file is never replaced: if the name is taken, the export is saved as `name (2).md`. Individual named themes can also be switched from the Command Palette (`⌘K` / `Ctrl+K`) or **Settings → Appearance**.

### macOS menu bar

On macOS these commands are also in the native menu bar, next to their key equivalents. Items the focused window cannot perform are disabled.

| Menu | Items |
| --- | --- |
| Shale | About Shale, Settings… (`⌘,`), Hide Shale (`⌘H`), Hide Others (`⌥⌘H`), Show All, Quit Shale (`⌘Q`) |
| Edit | Undo (`⌘Z`), Redo (`⇧⌘Z`), Cut (`⌘X`), Copy (`⌘C`), Paste (`⌘V`), Select All (`⌘A`) |
| View | Toggle Sidebar (`⌘B`), Toggle Inspector (`⌘I`), Zoom In (`⌘=`), Zoom Out (`⌘-`), Actual Size (`⌘0`) |
| Window | New Window (`⇧⌘N`), Minimize (`⌘M`), Zoom, Bring All to Front |
| Help | Keyboard Shortcuts (`⌘/`), Shale Documentation |

---

## Composer, Streaming & Tool Approvals

| Action | macOS | Windows / Linux | Behavior |
| --- | --- | --- | --- |
| Send message | `↵` | `Enter` | Submits the composer or Arena prompt (`submit_on_enter` via `InputEvent::PressEnter`) |
| Insert newline | `⇧↵` | `Shift+Enter` | Inserts a line break without submitting |
| Send prompt (global) | `⌘↵` | `Ctrl+Enter` | Registered as `SendPrompt` in `"Shale"` context; submits the active chat or Arena composer |
| Stop generation | `⌘.` | `Ctrl+.` | Cancels active chat or Arena streams, or a running branch compaction or title regeneration (`StopGeneration` → `AppCommand::StopGeneration`) |

**MCP tool approvals:** Pending MCP tool calls pause execution and display an inline approval card with the server name, tool name, and pretty-printed JSON arguments. Click **Approve** (`AppCommand::ApproveToolCall`) or **Deny** (`AppCommand::DenyToolCall`) on the card, or press `⌘.` / `Ctrl+.` (`StopGeneration`) to cancel the turn. (Global approve/deny keybindings are not currently bound in `actions.rs`.)

---

## Search & Find

| Action | macOS | Windows / Linux | GPUI Action (`shale::*`) | Notes |
| --- | --- | --- | --- | --- |
| Find in conversation / focus filter | `⌘F` | `Ctrl+F` | `FocusSearch` | Opens the in-chat find bar when messages are loaded (`Enter` / `Shift+Enter` step through matches, `Esc` closes); focuses the sidebar filter when the sidebar has focus or the chat is empty |
| Global full-text search | — | — | `OpenGlobalSearch` | No shortcut. Open it from the Command Palette (“Search conversations”). Runs SQLite FTS5 search across all conversations and jumps to the matching message |

---

## Assistant Presets

Built-in presets map to `hotkey_slot` slots `1`–`5`, and custom presets can bind slots `1`–`9` (`SelectPreset1`–`SelectPreset9`):

| Preset | macOS | Windows / Linux | Default Profile |
| --- | --- | --- | --- |
| General Assistant | `⌘1` | `Ctrl+1` | Active model, temperature `0.7` |
| Rust & Systems Engineer | `⌘2` | `Ctrl+2` | Anthropic `claude-sonnet-5-5`, temperature `0.2`, reasoning `medium` |
| Code Reviewer | `⌘3` | `Ctrl+3` | OpenAI `gpt-6.2-sol`, temperature `0.1` |
| Concise Technical Writer | `⌘4` | `Ctrl+4` | Active model, temperature `0.4` |
| Local Private | `⌘5` | `Ctrl+5` | Ollama `qwen4:35b-a3b`, temperature `0.5` (local model; web search, `@url`, and MCP servers can still go online) |
| Custom Presets | `⌘6`–`⌘9` | `Ctrl+6`–`Ctrl+9` | User-defined presets with `hotkey_slot` `6`–`9` |

---

## Lists, Overlays & Branch Navigation

| Action | macOS | Windows / Linux | Context |
| --- | --- | --- | --- |
| Move selection up / down | `↑` / `↓` | `Up` / `Down` | Command Palette, Global Search, and focused Sidebar thread list |
| Confirm selection | `↵` | `Enter` | Runs highlighted palette command, jumps to search hit, or opens focused sidebar thread |
| Next / previous find match | `↵` / `⇧↵` | `Enter` / `Shift+Enter` | In-chat find bar (`⌘F` / `Ctrl+F`) |
| Close overlay / find bar | `Esc` | `Esc` | Closes Command Palette, Global Search, In-Chat Find, Quick Ask, or cancels Edit & Branch |

**Branch navigation:** Click the `< 2/3 >` sibling controls on any branched message (`AppCommand::SwitchBranch`, `O(siblings + depth)`) or click any node in the Inspector's **Branch Map** (`AppCommand::SelectBranchNode`, `O(depth)`) to jump between branches in microseconds. A reply that is still streaming keeps running when you navigate away: the sibling counter shows `generating…` (or `approval needed`), and Stop still ends it. Opening a Global Search hit on an inactive branch also switches to that branch (`AppCommand::RevealMessage`).

---

## Quick Ask Mode

Quick Ask is designed for sub-second single-turn queries without leaving your workflow:

| Action | macOS | Windows / Linux | Behavior |
| --- | --- | --- | --- |
| Open / toggle Quick Ask | `⌘⇧Space` | `Ctrl+Shift+Space` | Opens the 680 px floating overlay (or launch directly with `shale --quick-ask`) |
| Submit & promote to full chat | `↵` | `Enter` | Persists the Quick Ask exchange into SQLite and opens it in the main thread (`AppCommand::PromoteQuickAsk`). The standalone `--quick-ask` window saves the exchange and closes; an answer that was stopped, failed or cut short is saved with that status. Text typed since the question was asked becomes the unsent draft of that chat |
| Switch to Arena | `⌘⇧A` | `Ctrl+Shift+A` | Opens the prompt in the 4-model Arena workspace (overlay only; not available in the standalone `--quick-ask` window) |
| Dismiss | `Esc` | `Esc` | Closes Quick Ask without persisting an unsubmitted scratch turn |

### System-wide shortcut

**Settings → Keybindings** sets the shortcut that opens Quick Ask from any app. It starts as `⌘⇧Space` / `Ctrl+Shift+Space`. The key in the table above always works inside Shale, whatever you choose here.

Shale refuses a shortcut that would interfere with something else:

- shortcuts that the operating system uses, such as `⌘Space` on macOS, `Win+E` on Windows, or `Ctrl+Alt+T` on Linux
- shortcuts that Shale uses in its own window, such as `⌘⇧N` / `Ctrl+Shift+N`
- keys without a modifier or with only `Shift`, except function keys
- on Windows, `Ctrl+Alt` with a key that types a character. Many keyboard layouts use it as `AltGr`, so it would block characters such as `@` or `€` in every app. On Linux, Shale allows it and shows a warning.

The shortcut you press, the one Settings shows, and the one Shale registers are meant to be the same key with the same modifiers. Shale looks up which key types a letter, digit, or punctuation character on your keyboard layout, and refuses the shortcut with a reason when it cannot be sure:

- a character that your layout types only with `Shift`, `⌥`, or `AltGr`, such as `/` on a German keyboard
- `Shift` with a digit or punctuation key, because the system reports the shifted character and not the key
- a character that more than one key types. On Linux (X11), this counts only if one of those keys needs `AltGr`. Otherwise each of them opens Quick Ask.

A key on the numeric keypad counts as the key with the same character in the main block, because Shale cannot tell them apart when you record a shortcut.

If a saved shortcut is no longer allowed, Shale tells you, keeps showing it in Settings, and uses the default until you choose another one. If it is allowed but your keyboard layout has no such key when Shale starts, Shale tells you and registers no global shortcut.

- **macOS:** Shale needs no Accessibility or Input Monitoring permission for this. Some macOS 15 versions refuse shortcuts whose only modifiers are `⌥` or `⌥⇧`. Add `⌘` or `⌃` if that happens. Letters, digits, and punctuation are looked up on the keyboard layout that is active when the shortcut is registered. After you switch to another layout, the shortcut stays on the same key until Shale starts again.
- **Windows:** punctuation keys follow the keyboard layout that is active when the shortcut is registered. After you switch to another layout, restart Shale to follow it. A character that needs `Shift` or `AltGr` on your layout cannot be used.
- **Linux (X11):** the shortcut follows a change of the keyboard layout, such as one from `setxkbmap`. If the new layout has no such key, or another app holds it, Settings says so, and **Re-probe portal** tries again. If several layouts are loaded and you switch between them, the shortcut stays on the same key. Record a shortcut while a layout with Latin letters is active. With another one, such as Russian, Shale takes the letter from the US position of the key, so next to a German, French, or Dvorak layout a different key than the one you pressed can open Quick Ask.
- **Linux (Wayland):** the desktop portal registers the shortcut. If the portal closes the session or restarts, Shale connects again and binds the shortcut once more by itself. It does that only once after each start, because some desktops ask you each time. After that, use **Re-probe portal** in Settings.

---

## Keybinding Architecture

Keybindings are registered on GPUI's action dispatch layer in `crates/shale-ui/src/actions.rs` using `gpui_kit::actions!` and `KeyBinding::new` scoped to the `"Shale"` root context, complemented by input and overlay key handlers in `crates/shale-ui/src/views/mod.rs`:

- **`"Shale"`** — Root workspace context handling navigation, mode switching, Settings (`cmd-,` / `ctrl-,`), Edit & Branch (`cmd-e` / `ctrl-e`), theme toggle (`cmd-shift-t` / `ctrl-shift-t`), presets (`1`–`9`), search, `SendPrompt`, and generation cancellation (`cmd-.` / `ctrl-.`).
- **macOS menu bar (`register_app_menus`)** — `crates/shale-ui/src/menus.rs` binds menu items to the same actions. GPUI reads the key equivalents from the keymap, so it runs after `register_keybindings`.
- **Input subscriptions (`InputEvent::PressEnter`)** — Composer, Arena composer, Quick Ask, Command Palette, Global Search, and In-Chat Find fields handle `Enter`, `Shift+Enter`, and `Cmd/Ctrl+Enter`.
- **Capture-phase list navigation (`handle_capture_key_down`)** — Handles plain `Up`, `Down`, `Enter`, and `Esc` inside the Command Palette, Global Search, Quick Ask, In-Chat Find, Edit & Branch mode, and Sidebar thread list.

Because `register_keybindings` binds `cmd-` on macOS (`#[cfg(target_os = "macos")]`) and `ctrl-` on Windows and Linux (`#[cfg(not(target_os = "macos"))]`), shortcuts follow native OS conventions out of the box.
