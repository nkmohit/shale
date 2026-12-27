# Keyboard Shortcuts

Shale is keyboard-first: every panel, mode, preset, and streaming control has a shortcut or a Command Palette entry.

**Discoverability tip:** Press `⌘K` (macOS) or `Ctrl+K` (Windows/Linux) to open the **Command Palette** and fuzzy-search actions with their shortcut badges. Press `⌘/` or `Ctrl+/` for the **keyboard cheat sheet**, or open **Settings → Keyboard shortcuts** (`⌘,` / `Ctrl+,`) for the same list.

The palette selects the best match, so `Enter` runs it. It never preselects **Approve tool call**, **Deny tool call**, **Stop generation**, **Delete active chat**, or **Quit Shale**: move to them with `↑` / `↓`, or click them. When they are the only matches, nothing is selected and `Enter` does nothing. A selected **Approve tool call** or **Deny tool call** counts only for the call that was waiting when you moved to it. When that call ends, nothing is selected until you move again.

---

## Shortcuts

These tables are generated from the `SHORTCUTS` table in `crates/shale-ui/src/actions.rs`, which also drives key registration, **Settings → Keyboard shortcuts**, and the cheat sheet. Edit that table, not this section. The `keybindings_doc_matches_shortcut_table` test fails when they differ and prints the expected text.

<!-- BEGIN GENERATED SHORTCUTS -->

### Navigation & search

| Action | macOS | Windows / Linux | GPUI Action (`shale::*`) | Notes |
| --- | --- | --- | --- | --- |
| Command Palette | `⌘K` | `Ctrl+K` | `OpenCommandPalette` | Searches actions, every Settings section, chats, models, presets, and themes |
| Quick Ask | `⌘⇧Space` | `Ctrl+Shift+Space` | `ToggleQuickAsk` | Opens or closes the floating Quick Ask overlay (or launch it standalone with `shale --quick-ask`) |
| New chat | `⌘N` | `Ctrl+N` | `NewChat` | Creates a chat and focuses the composer |
| New workspace window | `⌘⇧N` | `Ctrl+Shift+N` | `NewWindow` | Opens an independent window that shares the same engine |
| 4-model Arena | `⌘⇧A` | `Ctrl+Shift+A` | `ToggleArenaMode` | Switches between Chat and Arena. With Quick Ask open, opens its prompt in Arena |
| Settings | `⌘,` | `Ctrl+,` | `OpenSettings` | Opens the Settings workspace on the last section used. Move between sections with `Tab` and `↑` / `↓`, or open one from the Command Palette |
| Find in chat | `⌘F` | `Ctrl+F` | `FocusSearch` | Opens the find bar when the chat has messages. Focuses the sidebar filter when the sidebar has focus or the chat is empty |
| Search all chats | `⌘⇧F` | `Ctrl+Shift+F` | `OpenGlobalSearch` | Opens full-text search across all chats |
| Focus composer | `⌘L` | `Ctrl+L` | `FocusComposer` | Moves focus to the chat message composer |
| Toggle sidebar | `⌘B` | `Ctrl+B` | `ToggleSidebar` | Shows or collapses the chat sidebar |
| Toggle inspector | `⌘I` | `Ctrl+I` | `ToggleInspector` | Shows or hides the Inspector (parameters, usage, MCP, branch map) |
| Open Inspector Request tab | — | — | `OpenInspectorRequestTab` | Opens the Inspector panel on the redacted Request tab for the active message |
| Next / previous workspace region | `F6 / ⇧F6` | `F6 / Shift+F6` | `CyclePaneNext`, `CyclePanePrev` | Moves focus between the sidebar, chat messages, MCP request, composer, and Inspector |
| Keyboard shortcuts | `⌘/` | `Ctrl+/` | `ToggleKeyboardCheatSheet` | Shows or hides the keyboard cheat sheet |
| Dismiss overlay / cancel edit | `Esc` | `Esc` | `DismissOverlay` | Closes the open overlay, menu, or find bar, or cancels a pending delete confirmation. Otherwise cancels Edit & branch, then closes the artifact pane |

### Sidebar & folders

| Action | macOS | Windows / Linux | GPUI Action (`shale::*`) | Notes |
| --- | --- | --- | --- | --- |
| Archive / unarchive active chat | — | — | `ArchiveActiveConversation` | Archives the active chat, or restores it if already archived |
| Toggle archived filter | — | — | `ToggleArchivedFilter` | Shows or hides archived chats in the sidebar and sidebar search |
| Tag active chat | — | — | `TagActiveConversation` | Opens the inline tag input for the active chat in the sidebar |
| Select all visible chats | — | — | `SelectAllVisibleChats` | Selects all visible chats in the sidebar for bulk actions |
| Move folder up / down | `⌥↑ / ⌥↓` | `Alt+Up / Alt+Down` | `MoveFolderUp`, `MoveFolderDown` | Reorders the focused sidebar folder among its siblings while the sidebar list has focus |
| Indent / outdent folder | `⌥→ / ⌥←` | `Alt+Right / Alt+Left` | `IndentFolder`, `OutdentFolder` | Nests the focused sidebar folder under the folder above it or moves it up one level while the sidebar list has focus |

### Composer & streaming

| Action | macOS | Windows / Linux | GPUI Action (`shale::*`) | Notes |
| --- | --- | --- | --- | --- |
| Send prompt | `⌘↵` | `Ctrl+Enter` | `SendPrompt` | Sends the chat or Arena prompt in either send-key mode. In Quick Ask, opens the exchange in a full chat |
| Stop generation | `⌘.` | `Ctrl+.` | `StopGeneration` | Cancels the active chat, Arena, or Quick Ask stream, or a running branch compaction or title regeneration |
| Attach file | `⌘U` | `Ctrl+U` | `AttachFile` | Opens the file picker and attaches files to the message |
| Start or stop dictation | `⌘⇧L` | `Ctrl+Shift+L` | `ToggleDictation` | Records into the draft and transcribes it. `Esc` discards. See [Voice](VOICE.md) |
| Paste raw text | `⌘⇧V` | `Ctrl+Shift+V` | `PasteRaw` | Pastes into the focused composer without collapsing long text into a snippet attachment |
| System prompt editor | `⌘⇧S` | `Ctrl+Shift+S` | `ToggleSystemPromptEditor` | Shows or hides the system prompt editor in the Inspector |
| Context budget breakdown | `⌘⇧B` | `Ctrl+Shift+B` | `ToggleContextBudget` | Shows or hides token usage by system prompt, history, attachments, and draft |

### Tool approval

| Action | macOS | Windows / Linux | GPUI Action (`shale::*`) | Notes |
| --- | --- | --- | --- | --- |
| Approve tool call | `⌘↵` | `Ctrl+Enter` | `ApprovePendingTool` | Approves the first pending MCP tool call. Active in Chat while an approval card is waiting, no overlay is open, the composer is empty, and focus is in the composer or outside text inputs |
| Deny tool call | `⌘⌫` | `Ctrl+Backspace` | `DenyPendingTool` | Denies the first pending MCP tool call, under the same conditions |

### Chat & presets

| Action | macOS | Windows / Linux | GPUI Action (`shale::*`) | Notes |
| --- | --- | --- | --- | --- |
| Edit & branch | `⌘E` | `Ctrl+E` | `EditAndBranch` | Loads your latest message and its attachments into the composer to create a sibling branch. Press `Esc` to cancel. An unsent draft is set aside and comes back after you cancel or send |
| Regenerate last response | `⌘R` | `Ctrl+R` | `RegenerateLastResponse` | Regenerates the latest assistant reply on the active branch when idle |
| Copy last response | `⌘⇧Y` | `Ctrl+Shift+Y` | `CopyLastResponse` | Copies the Markdown of the latest non-empty assistant reply |
| Copy last code block | `⌘⇧K` | `Ctrl+Shift+K` | `CopyLastCodeBlock` | Copies the latest fenced code block from the active branch |
| Previous / next sibling branch | `⌘⌥← / ⌘⌥→` | `Ctrl+Alt+Left / Ctrl+Alt+Right` | `PrevSiblingBranch`, `NextSiblingBranch` | Switches the last branched message on the active path to its previous or next sibling |
| Rename active chat | `F2` | `F2` | `RenameActiveConversation` | Opens inline rename for the active chat in the sidebar, or the focused sidebar row |
| Delete active chat | `⌘⇧⌫` | `Ctrl+Shift+Backspace` | `DeleteActiveConversation` | Asks for confirmation, then permanently deletes the active chat |
| Compact & summarize branch | `⌘⇧M` | `Ctrl+Shift+M` | `CompactActiveBranch` | Summarizes the active branch into a new continuation branch |
| Regenerate title | `⌘⇧R` | `Ctrl+Shift+R` | `RegenerateConversationTitle` | Generates a new title for the chat |
| Select preset 1–9 | `⌘1 – ⌘9` | `Ctrl+1 – Ctrl+9` | `SelectPreset1` – `SelectPreset9` | Applies the preset assigned to that slot. See [Presets](#presets) |

### Arena

| Action | macOS | Windows / Linux | GPUI Action (`shale::*`) | Notes |
| --- | --- | --- | --- | --- |
| Toggle Arena blind mode | — | — | `ToggleArenaBlindMode` | Hides or shows model names, badges, and costs in Arena until you vote or reveal |
| Reveal Arena models | — | — | `RevealArenaModels` | Reveals hidden model names and metrics in a blind Arena session without voting |

### Artifacts

| Action | macOS | Windows / Linux | GPUI Action (`shale::*`) | Notes |
| --- | --- | --- | --- | --- |
| Toggle artifact pane | `⌘⇧E` | `Ctrl+Shift+E` | `ToggleArtifactPane` | Shows or hides the artifact pane. The other keys in this table work while it is open |
| Cycle artifact view | `⌘⇧D` | `Ctrl+Shift+D` | `CycleArtifactViewMode` | Steps through the available code, unified diff, split diff, and preview views |
| Previous / next artifact version | `⌘[ / ⌘]` | `Ctrl+[ / Ctrl+]` | `PrevArtifactVersion`, `NextArtifactVersion` | Steps through the revisions of the artifact |
| Previous / next diff hunk | `⌥↑ / ⌥↓` | `Alt+Up / Alt+Down` | `PrevDiffHunk`, `NextDiffHunk` | Steps through the changes in the selected revision |
| Copy artifact | `⌘⇧C` | `Ctrl+Shift+C` | `CopyActiveArtifact` | Copies the selected revision to the clipboard |

### Appearance & zoom

| Action | macOS | Windows / Linux | GPUI Action (`shale::*`) | Notes |
| --- | --- | --- | --- | --- |
| Toggle theme | `⌘⇧T` | `Ctrl+Shift+T` | `ToggleTheme` | Switches between Shale Dark and Shale Light |
| Performance chip | `⌘⇧P` | `Ctrl+Shift+P` | `TogglePerfChip` | Shows or hides live memory and frame rate in the title bar |
| Zoom in | `⌘= / ⌘+` | `Ctrl+= / Ctrl++` | `ZoomIn` | Increases the interface font size |
| Zoom out | `⌘-` | `Ctrl+-` | `ZoomOut` | Decreases the interface font size |
| Reset zoom | `⌘0` | `Ctrl+0` | `ZoomReset` | Restores the default interface font size |

### macOS app & window

| Action | macOS | Windows / Linux | GPUI Action (`shale::*`) | Notes |
| --- | --- | --- | --- | --- |
| About Shale | — | — | `About` | Shows the version. In the Shale menu and the Command Palette |
| Hide Shale | `⌘H` | — | `Hide` | Hides every Shale window |
| Hide others | `⌘⌥H` | — | `HideOthers` | Hides all other apps |
| Show all apps | — | — | `ShowAll` | Shows hidden apps again. In the Shale menu and the Command Palette |
| Quit Shale | `⌘Q` | — | `Quit` | Closes all windows and quits |
| Minimize window | `⌘M` | — | `Minimize` | Minimizes the active window to the Dock |
| Zoom window | — | — | `ZoomWindow` | Switches the active window between its own size and the size of the screen. In the Window menu and the Command Palette |
| Bring all to front | — | — | `BringAllToFront` | Raises every Shale window. In the Window menu and the Command Palette |
| Shale documentation | — | — | `OpenDocumentation` | Opens the documentation in the browser. In the Help menu and the Command Palette |

<!-- END GENERATED SHORTCUTS -->

The source in the Artifact Pane has two more keys:

| Action | macOS | Windows / Linux | Notes |
| --- | --- | --- | --- |
| Copy selected artifact lines | `⌘C` | `Ctrl+C` | Copies the lines selected in the Artifact Pane source, each in full. Needs keyboard focus there: click a line or press `Tab` |
| Scroll artifact code sideways | `←` `→` `Home` `End` | `←` `→` `Home` `End` | Works while the Artifact Pane source has keyboard focus |

**Recent notifications** has no shortcut. Open it from the Command Palette. It lists the last 50 notifications of this session, including errors whose toasts are gone. Scroll with `↑` / `↓`, `Page Up` / `Page Down`, `Home` / `End`.

> **Exporting chats:** Export the current chat to Markdown, lossless branched JSON, or a shareable HTML file from **Settings → Data** (`⌘,` / `Ctrl+,`), or run **Export chat** in the Command Palette. An existing file is replaced only if you choose it with **Browse…** and confirm. (On Linux the desktop shows this dialog and asks for the confirmation. A desktop whose dialog never asks replaces the file you choose.) If another file has taken its place or it has changed since then, Shale asks again. For a typed path or the default name, if the name is taken, the export is saved as `name (2).md`. Individual named themes can also be switched from the Command Palette or **Settings → Appearance**.

### Linux PRIMARY selection

On X11 and Wayland, text selected in a message or a text field goes to the PRIMARY selection, and the middle mouse button pastes it into the text field under the pointer. The normal clipboard is not changed. Masked fields such as API keys are never offered.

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

## Text Input Keys

The chat composer and the Arena composer handle these keys themselves. Slash commands are only available in the chat composer:

| Action | macOS | Windows / Linux | Behavior |
| --- | --- | --- | --- |
| Send message | `↵` | `Enter` | Submits the prompt when the send mode is **Enter sends** (the default). In the chat composer, Undo (`⌘Z` / `Ctrl+Z`) brings the sent text back, without its attachments |
| Insert newline | `⇧↵` | `Shift+Enter` | Inserts a line break without submitting |
| Slash commands | `/` | `/` | Opens slash commands and prompts at the start of the chat composer |

Change the send mode in **Settings → General** or with **Toggle send-key mode** in the Command Palette. In the other mode, `Enter` inserts a newline and only `⌘↵` / `Ctrl+Enter` sends.

**MCP tool approvals:** Pending MCP tool calls pause execution and display an inline approval card with the server name, tool name, and pretty-printed JSON arguments. Click **Approve** (`AppCommand::ApproveToolCall`) or **Deny** (`AppCommand::DenyToolCall`) on the card, or press `⌘↵` / `Ctrl+Enter` to approve and `⌘⌫` / `Ctrl+Backspace` to deny. The keys answer the call only while the composer is empty (no text, no attachments, no URL still being fetched, no open template fields, and no send waiting for the over-budget confirmation) and focus is in the composer or outside text inputs. With a draft in the focused composer, they edit or send the draft as usual. With a draft and focus elsewhere, they do not answer the call or send the draft. A key that is held down answers one call at most: release both `⌘` / `Ctrl` and the key before you answer the next one. The card shows the key hints only while the keys answer the call.

Other text inputs in Chat, such as the find bar and the sidebar filter, keep both keys, and neither key approves or denies the call from there. `⌘⌫` / `Ctrl+Backspace` deletes text. `⌘↵` / `Ctrl+Enter` does what the field uses it for, such as jumping to the next match in the find bar. It sends the composer's draft from there only when no call is waiting. While an overlay is open, the keys do not act on the approval card, but `⌘↵` / `Ctrl+Enter` can still decide the call from the Command Palette:

- With the Command Palette, Global Search, or the model picker open over Chat, it runs the selected entry, like `Enter`, and does not send the composer's prompt. In the Command Palette, if you moved to **Approve tool call**, **Deny tool call**, or **Stop generation**, that entry decides the call.
- With the cheat sheet open, the key does nothing. The sheet has the focus, so the composer does not get the key.
- In Quick Ask, it opens the exchange in a full chat and leaves the call waiting.

**Approve tool call** and **Deny tool call** in the Command Palette name the tool and its server. They act only on the call that was waiting when you opened the palette. If another call has taken its place, they disappear until you open the palette again. They work with a draft in the composer too. If you scrolled the selected entry out of view, the first `Enter` only brings it back.

Press `⌘.` / `Ctrl+.` (`StopGeneration`) to cancel the turn.

---

## Prompt Templates

Type `/` in the chat composer to pick a prompt template, or type `/command text` to fill its first field without a default. While the first word of your message is a template command, the menu or a line above the composer says what the send key will do.

| Action | macOS | Windows / Linux | Behavior |
| --- | --- | --- | --- |
| Run `/command text` | `↵` or `⌘↵` | `Enter` or `Ctrl+Enter` | Sends the filled-in prompt if your text was all it needed. Otherwise opens its fields. A template that uses the clipboard always opens its fields first |
| Run `/command` alone | `↵` or `⌘↵` | `Enter` or `Ctrl+Enter` | Opens the fields, or puts the prompt into the composer if it has none. Clipboard text is part of that prompt. Nothing is sent yet |
| Send the line as typed | `Esc`, then the send key | `Esc`, then the send key | `Esc` closes the menu or the line above the composer, and your message stays plain text until you change it |
| Next / previous field | `⇥` / `⇧⇥` | `Tab` / `Shift+Tab` | Moves between the fields of the open template |
| New line in a field | `⇧↵` | `Shift+Enter` | Adds a line. Fields keep the line breaks of pasted text |
| Insert the prompt | `↵` | `Enter` | Puts the filled-in prompt into the composer, where you can check it before you send it |
| Cancel | `Esc` | `Esc` | Closes the fields and puts back the line you typed |

If **Settings → General** is set to send with `⌘↵` / `Ctrl+Enter`, `/command text` runs only with that key, and `Enter` adds a line.

Holding a key does one step only. Release it before you insert or send what it opened.

Open fields stay as they are when you switch to another chat, Arena, or Settings.

---

## Presets

Built-in presets map to `hotkey_slot` slots `1`–`5`, and custom presets can bind slots `1`–`9` (`SelectPreset1`–`SelectPreset9`). A slot belongs to one preset: saving a preset on a slot that is in use moves the slot to it.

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
| Move selection up / down | `↑` / `↓` | `Up` / `Down` | Command Palette, model picker, Global Search, and focused Sidebar list (threads and folders; choosing a chat focuses the composer; from there `F6` moves to the list, or to the Inspector first if that is open) |
| Move by a page, or to the first / last model | `Page Up` / `Page Down`, `Home` / `End` | `Page Up` / `Page Down`, `Home` / `End` | Model picker |
| Confirm selection | `↵` | `Enter` | Runs highlighted palette command, picks the highlighted model, jumps to search hit, or opens focused sidebar thread or toggles focused sidebar folder |
| Close / open folder | `←` / `→` | `Left` / `Right` | Focused Sidebar row. `Left` on a thread goes to its folder, `Right` on an open folder goes to its first thread |
| Rename thread or folder | `F2` | `F2` | Focused Sidebar row |
| Delete thread | `⌫` | `Delete` or `Backspace` | Focused Sidebar thread. Asks first |
| Open thread actions | `⇧F10` | `Shift+F10` or `Menu` | Focused Sidebar thread. `Tab` goes to the actions |
| Next / previous find match | `↵` / `⇧↵` | `Enter` / `Shift+Enter` | In-chat find bar (`⌘F` / `Ctrl+F`) |
| Move between controls | `⇥` / `⇧⇥` | `Tab` / `Shift+Tab` | Whole window. While the Command Palette, model picker, Global Search, Keyboard Cheat-Sheet, or Quick Ask is open, focus stays inside it and `F6` / `Shift+F6` do nothing |
| Activate focused control | `↵` / `Space` | `Enter` / `Space` | Buttons, chips, cards, and Global Search filters |
| Change section or segment | `↑` `↓` `←` `→` | `Up` `Down` `Left` `Right` | Focused Settings navigation item or Inspector reasoning-effort segment |
| Close overlay / find bar | `Esc` | `Esc` | Closes Command Palette, model picker, Global Search, In-Chat Find, Quick Ask, or cancels Edit & Branch. Closing an overlay or the artifact list returns focus to the control that opened it. If `Enter` closed the overlay and is still held, it does nothing more until you release it |

**Branch navigation:** Click the `< 2/3 >` sibling controls on any branched message (`AppCommand::SwitchBranch`, `O(siblings + depth)`), press `⌘⌥←` / `⌘⌥→` (`Ctrl+Alt+Left` / `Ctrl+Alt+Right`) to step the last branched message on the active path (on Linux desktops that reserve `Ctrl+Alt+Left` / `Ctrl+Alt+Right` for workspace switching, use **Previous sibling branch** and **Next sibling branch** in the Command Palette), or click any node in the Inspector's **Branch Map** (`AppCommand::SelectBranchNode`, `O(depth)`) to jump between branches in microseconds. A reply that is still streaming keeps running when you navigate away: the sibling counter shows `generating…` (or `approval needed`), and Stop still ends it. Opening a Global Search hit on an inactive branch also switches to that branch (`AppCommand::RevealMessage`).

**Deleting a message or branch:** Right-click a message (or press `Shift+F10` while focus is inside it) and choose **Delete message…**, then confirm above the composer; `Esc` cancels. The message and every reply below it are removed permanently (`AppCommand::DeleteMessage`), while sibling branches are kept.

---

## Quick Ask Mode

Quick Ask is designed for sub-second single-turn queries without leaving your workflow:

| Action | macOS | Windows / Linux | Behavior |
| --- | --- | --- | --- |
| Open / toggle Quick Ask | `⌘⇧Space` | `Ctrl+Shift+Space` | Opens the 680 px floating overlay (or launch directly with `shale --quick-ask`) |
| Ask (answer in place) | `↵` | `Enter` | Streams the answer inside the Quick Ask card without creating a conversation |
| Open in full chat | `⌘↵` | `Ctrl+Enter` | Saves the exchange as a conversation and opens it in the main thread (`AppCommand::PromoteQuickAsk`). The standalone `--quick-ask` window saves the exchange and closes; an answer that was stopped, failed or cut short is saved with that status. Text typed since the question was asked becomes the unsent draft of that chat |
| Open this prompt in Arena | `⌘⇧A` | `Ctrl+Shift+A` | Carries the prompt into the 4-model Arena composer (overlay only; not available in the standalone `--quick-ask` window) |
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
- **Linux (X11):** the shortcut follows a change of the keyboard layout, such as one from `setxkbmap`. If the new layout has no such key, or another app holds it, Settings says so, and **Check again** tries again. If several layouts are loaded and you switch between them, the shortcut stays on the same key. Record a shortcut while a layout with Latin letters is active. With another one, such as Russian, Shale takes the letter from the US position of the key, so next to a German, French, or Dvorak layout a different key than the one you pressed can open Quick Ask.
- **Linux (Wayland):** the desktop portal registers the shortcut. If the portal closes the session or restarts, Shale connects again and binds the shortcut once more by itself. It does that only once after each start, because some desktops ask you each time. After that, use **Check again** in Settings.

---

## Keybinding Architecture

Actions are declared with `gpui_kit::actions!` in `crates/shale-ui/src/actions.rs`. The `SHORTCUTS` table in the same file gives each action its keys, label, and context, and `register_keybindings` binds them. Input and overlay key handlers in `crates/shale-ui/src/views/root_keyboard.rs` cover the rest:

- **`"Shale"`**: root workspace context that every shortcut is scoped to.
- **`"Shale && PendingApproval"`**: added while a tool approval is waiting in Chat and no overlay is open. The approve and deny keys take precedence over `SendPrompt` here. Their handler answers the call only while the composer is empty and focus is in the composer or outside text inputs. Otherwise it passes the key on.
- **`"ShaleComposer"`**: wraps the chat composer's text input. The approve and deny keys are also bound at its depth, so their handler runs before the input's own editing keys. With a draft, it passes the key on to the editing or send command. Other text inputs are not matched. They handle the key first, and the workspace handler then declines it.
- **macOS menu bar (`register_app_menus`)**: `crates/shale-ui/src/menus.rs` binds menu items to the same actions. GPUI reads the key equivalents from the keymap, so it runs after `register_keybindings`.
- **Input subscriptions (`InputEvent::PressEnter`)**: the composer, Arena composer, Quick Ask, Command Palette, Global Search, and In-Chat Find fields handle `Enter`, `Shift+Enter`, and `Cmd/Ctrl+Enter`.
- **Capture-phase keys (`handle_capture_key_down`)**: plain `Up`, `Down`, `Enter`, and `Esc` inside the Command Palette, Global Search, Quick Ask, In-Chat Find, Edit & Branch mode, and the Sidebar list, which also handles `Left`, `Right`, `F2`, `Delete`, `Backspace`, `Shift+F10`, and `Menu`.

`register_keybindings` binds the `mac` keys on macOS and the `other` keys on Windows and Linux, so shortcuts follow each platform's conventions. Every new action must be added to `SHORTCUTS` and to the Command Palette (or to the allow-list in its test); tests enforce both. Set `needs_explicit_choice` in `SHORTCUTS` for an action that approves, allows, denies, stops, deletes, clears, or quits something, so that the palette never preselects it.
