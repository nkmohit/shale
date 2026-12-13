# Keyboard Shortcuts

Shale is keyboard-first: every panel, mode, preset, branch, and tool approval action is reachable without leaving the home row.

**Discoverability tip:** Hold `⌘` (macOS) or `Ctrl` (Windows/Linux) for 600 ms to overlay shortcut badges directly on visible controls in the title bar, composer, and action cards.

---

## Navigation & Workspace

| Action | macOS | Windows / Linux | Notes |
| --- | --- | --- | --- |
| Open Command Palette | `⌘K` | `Ctrl+K` | Fuzzy search actions, conversations, models, presets, and themes |
| Toggle Quick Ask | `⌘⇧Space` | `Ctrl+Shift+Space` | Opens floating Quick Ask overlay (or standalone `--quick-ask` window) |
| New conversation | `⌘N` | `Ctrl+N` | Creates a fresh chat thread and focuses the composer |
| Open 4-Model Arena | `⌘⇧A` | `Ctrl+Shift+A` | Switches to side-by-side Arena mode (up to 4 concurrent models) |
| Toggle Sidebar | `⌘B` | `Ctrl+B` | Shows or collapses the left conversation sidebar |
| Toggle Inspector | `⌘I` | `Ctrl+I` | Shows or hides the right Inspector (parameters, usage, MCP, branch map) |
| Export conversation | `⌘E` | `Ctrl+E` | Exports the active conversation to Markdown or JSON |
| Toggle performance chip | `⌘⇧P` | `Ctrl+Shift+P` | Shows or hides the live RSS & FPS indicator in the title bar |
| Dismiss overlay / cancel | `Esc` | `Esc` | Closes Command Palette, Quick Ask, Global Search, or dialogs |

---

## Composer, Streaming & Tool Approvals

| Action | macOS | Windows / Linux | Notes |
| --- | --- | --- | --- |
| Send message | `↵` | `Enter` | Submits the composer prompt when `submit_on_enter` is enabled |
| Insert newline | `⇧↵` | `Shift+Enter` | Inserts a line break without submitting |
| Force send / Promote / Approve | `⌘↵` | `Ctrl+Enter` | Submits composer; promotes Quick Ask to a persisted chat; approves a pending MCP tool call |
| Stop generation | `⌘.` | `Ctrl+.` | Cancels active chat or Arena streams (`AppCommand::StopGeneration`) |
| Deny pending MCP tool call | `⌘⌫` | `Ctrl+Backspace` | Denies the active pending MCP approval card without invoking the server |

---

## Search & Find

| Action | macOS | Windows / Linux | Notes |
| --- | --- | --- | --- |
| Find in conversation | `⌘F` | `Ctrl+F` | Searches and highlights matches inside the active conversation |
| Global full-text search | `⌘⇧F` | `Ctrl+Shift+F` | Runs SQLite FTS5 search across all conversations and jumps to the matching message |

---

## Assistant Presets

Built-in presets map directly to `hotkey_slot` slots `1`–`5` (custom presets can bind slots `1`–`9` via `AssistantPreset.hotkey_slot`):

| Preset | macOS | Windows / Linux | Default Profile |
| --- | --- | --- | --- |
| General Assistant | `⌘1` | `Ctrl+1` | Active model, temperature `0.7` |
| Rust & Systems Engineer | `⌘2` | `Ctrl+2` | Anthropic `claude-sonnet-4-20250514`, temperature `0.2`, reasoning `medium` |
| Code Reviewer | `⌘3` | `Ctrl+3` | OpenAI `gpt-4.1`, temperature `0.1` |
| Concise Technical Writer | `⌘4` | `Ctrl+4` | Active model, temperature `0.4` |
| Local Private | `⌘5` | `Ctrl+5` | Ollama `qwen2.5-coder:14b`, temperature `0.5` (100% offline) |

---

## Lists, Overlays & Branch Navigation

| Action | macOS | Windows / Linux | Context |
| --- | --- | --- | --- |
| Move selection up / down | `↑` / `↓` | `Up` / `Down` | Sidebar thread list, Command Palette, Global Search, Theme picker (live preview) |
| Confirm selection | `↵` | `Enter` | Opens highlighted conversation, runs palette command, or jumps to search hit |
| Switch sibling branch | `←` / `→` | `Left` / `Right` | Navigates `< 2/3 >` sibling forks on a focused branched message (`AppCommand::SwitchBranch`) |
| Revert preview / close | `Esc` | `Esc` | Reverts live theme preview in Command Palette or closes the active modal |

---

## Quick Ask Mode

Quick Ask is designed for sub-second single-turn queries without leaving your workflow:

| Action | macOS | Windows / Linux | Behavior |
| --- | --- | --- | --- |
| Open / toggle Quick Ask | `⌘⇧Space` | `Ctrl+Shift+Space` | Opens the 680 px floating overlay (or launch directly with `shale --quick-ask`) |
| Submit query | `↵` | `Enter` | Streams response inline below the prompt bar |
| Promote to full chat | `⌘↵` | `Ctrl+Enter` | Persists the exchange into SQLite and opens it in the main thread (`AppCommand::PromoteQuickAsk`) |
| Open in Arena | `⌘⇧A` | `Ctrl+Shift+A` | Sends the Quick Ask prompt to 4-model Arena comparison |
| Dismiss | `Esc` | `Esc` | Closes Quick Ask without persisting the scratch turn |

---

## Keybinding Architecture

Keybindings are registered on GPUI's action dispatch layer using `gpui_kit::actions!` and `KeyBinding::new` scoped to two primary key contexts:

- **`"Shale"`** — Root workspace context handling navigation, mode switching, presets, search, and generation cancellation.
- **`"Input"`** — Composer and text field context handling `Enter`, `Shift+Enter`, and `Cmd/Ctrl+Enter` (`InputEvent::PressEnter { secondary, shift }`).

Because GPUI resolves platform modifiers dynamically (`cmd-` on macOS, `ctrl-` on Windows and Linux), shortcuts follow native OS conventions out of the box.
