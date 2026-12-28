# English is the source language. Every key used in the code must exist here, and
# any key that another catalog lacks falls back to this file. See docs/LOCALIZATION.md.

## Shared

online = Online
name-with-hint = { $name } ({ $hint })
new-chat = New chat
new-folder = New folder
rename = Rename
appearance-dark = Dark
appearance-light = Light
reset = Reset

## Relative time in the narrow sidebar column. Keep these as short as possible.

time-now = now
time-minutes = { $count }m
time-hours = { $count }h
time-days = { $count }d

## Workspace modes

mode-chat = Chat
mode-arena = Arena
mode-settings = Settings

## Title bar

titlebar-toggle-sidebar = Toggle sidebar
titlebar-mode-switcher = Workspace mode switcher
titlebar-open-quick-ask = Open Quick Ask
titlebar-quick-ask = Quick Ask
titlebar-shortcuts = Keyboard shortcuts
titlebar-toggle-theme = Toggle color theme
titlebar-toggle-theme-tip = Toggle Dark / Light theme
titlebar-toggle-inspector = Toggle inspector
titlebar-open-settings = Open Settings

## Sidebar

sidebar-collapsed = Sidebar collapsed
sidebar-label = Chat sidebar
sidebar-list = Chats
sidebar-new-chat = New chat
sidebar-search-all = Search all chats
sidebar-arena-mode = Arena mode
sidebar-filter = Filter chats
sidebar-this-month = This month
sidebar-spend = Monthly spend: { $spent } / { $budget } ({ $percent }, { $status })
sidebar-spend-ok = ok
sidebar-spend-warning = warning
sidebar-spend-over = over-budget
sidebar-pinned = PINNED
sidebar-folders = FOLDERS
sidebar-folders-label = Folders
sidebar-today = TODAY
sidebar-yesterday = YESTERDAY
sidebar-create-folder = Create new folder
sidebar-folder-name = New folder name
sidebar-create-folder-confirm = Confirm create folder
sidebar-create-folder-cancel = Cancel create folder
sidebar-add-folder = Add folder
sidebar-rename-folder = Rename folder
sidebar-rename-folder-confirm = Confirm folder rename
sidebar-rename-folder-index = Rename folder { $name }
sidebar-delete-folder-index = Delete folder { $name }
sidebar-rename-chat = Rename chat
sidebar-rename-chat-save = Save rename
sidebar-rename-chat-cancel = Cancel rename
sidebar-thread-actions = Actions for { $name }
sidebar-pin = Pin
sidebar-unpin = Unpin
sidebar-fork = Duplicate chat
sidebar-open-window = Open in new window
sidebar-delete-chat = Delete chat
sidebar-delete-chat-name = Delete chat { $name }
sidebar-delete-chat-tip = Delete chat { $name } and its branches
sidebar-unfile = Remove from folder
sidebar-unfile-name = Remove from folder { $name }
sidebar-empty = No chats yet
sidebar-empty-hint = Start one with New chat. Your chats will be listed here.
sidebar-no-matches = No chats match “{ $query }”
sidebar-no-matches-hint = This field filters titles. To search message text, choose “Search chats” in the Command Palette.
sidebar-clear-search = Clear search

## Input placeholders

placeholder-search = Search
placeholder-composer = Ask anything
placeholder-arena-composer = Send one prompt to all Arena columns…
placeholder-quick-ask = Ask Shale…
placeholder-palette = Type a command, model, preset, or theme…
placeholder-model-filter = Filter models or providers…
placeholder-global-search = Search all chats…
placeholder-find = Find in chat…
placeholder-folder-name = Folder name…
placeholder-rename = New title…

## Empty state

empty-label = New chat welcome
empty-title = What are we building?
empty-subtitle = Local-first. Any model. Your keys stay in the OS keychain.
empty-import = Import chats
empty-import-desc = ChatGPT, Claude, Cherry Studio, Chatbox & Open WebUI
empty-local = Connect local models
empty-local-online =
    { $count ->
        [one] { $count } local runtime online — ready to chat
       *[other] { $count } local runtimes online — ready to chat
    }
empty-local-ollama = Ollama detected on :11434 — scan for more runtimes
empty-local-discover = Auto-discover Ollama, LM Studio, vLLM & llama.cpp
empty-local-online-hint = online
empty-arena = Launch 4-model Arena
empty-arena-desc = Compare Claude, GPT, Gemini & local Llama side-by-side

## Settings navigation

settings-label = Settings workspace
settings-content = Settings content pane
settings-nav-heading = SETTINGS
settings-tab-general = General
settings-tab-providers = Providers
settings-tab-mcp = MCP servers
settings-tab-appearance = Appearance
settings-tab-presets = Presets
settings-tab-prompts = Prompts
settings-tab-keybindings = Keyboard shortcuts
settings-tab-usage = Usage & cost
settings-tab-data = Data

## Settings: General

general-subtitle = Composer send behavior, density, typography scale, and privacy-first updates.
general-language = Language
general-language-desc = Language of the interface. Parts that are not translated yet stay in English.
general-language-unreviewed = { $language } (not checked by a native speaker)
general-send = Composer send shortcut
general-send-desc = Choose whether Enter sends immediately or inserts a newline.
general-send-with = { $shortcut } sends
general-font-size = Interface font size
general-font-size-desc = Same zoom as UI zoom in Appearance: title bar, sidebar, Settings navigation, messages, composer, and buttons ({ $increase } / { $decrease } / { $reset }).
general-font-size-option = Font size { $size }px
general-density = Compact row density
general-density-desc = Tighter padding across sidebar chats, messages, and inspector panels.
general-perf = Show live performance chip in title bar
general-perf-desc = Show live memory usage and frame rate in the title bar.
general-timestamps = Show message timestamps
general-timestamps-desc = Display time sent beside each message header.
general-auto-title = Auto-title new chats
general-auto-title-desc = Automatically summarize your first message into a short sidebar title.
general-auto-title-off = Off
general-auto-title-active = Active model
general-auto-title-fast = Fast utility model
general-response-wait = Wait for a model server to respond
general-response-wait-desc = Stop a request if the server has not started its response in this time. Slow local models may need longer. Once a response has started, 60 seconds without data still stops it.
general-max-tool-rounds = Max tool rounds per turn
general-max-tool-rounds-desc = Maximum provider rounds per turn when calling tools ({ $min }–{ $max }). When reached, Shale pauses and lets you continue with another batch.
general-max-tool-rounds-dec = Decrease max tool rounds
general-max-tool-rounds-inc = Increase max tool rounds
general-max-tool-rounds-value = Max tool rounds { $count }
general-auto-context = Context limit handling
general-auto-context-desc = Choose what happens when a chat exceeds the model's context window. Auto-compact also retries once if the provider reports a context-length error.
general-auto-context-off = Ask first
general-auto-context-compact = Auto-compact
general-auto-context-drop = Drop oldest
general-auto-compact-threshold = Auto-compact threshold
general-auto-compact-threshold-desc = Start summarizing earlier turns when estimated context usage reaches this share of the model's window.
general-updates-label = Software updates
general-updates = Updates
general-updates-local = No update check run
general-updates-local-desc = No background telemetry or automatic update checks.
general-updates-check = Check for updates
general-updates-checking = Checking GitHub releases (SHA-256 verified)…
general-updates-current = You are up to date (Shale v{ $version } · SHA-256 verified release channel).
general-updates-found = Update available: Shale v{ $version } ({ $tag }).
general-updates-failed = Update check failed: { $message }
general-updates-available = Update available { $tag }
general-updates-release = Release { $tag }
general-updates-startup = Check for updates on startup
general-updates-startup-desc = Off by default. Checks signed GitHub releases once on startup unless a local-only preset is active.
general-updates-open-release = Open release page
general-updates-installer = Installer: { $name }
general-updates-copy-sha256 = Copy SHA-256
general-updates-download-verify = Download & verify
general-updates-cancel-download = Cancel
general-updates-downloading = Downloading…
general-updates-downloading-bytes = Downloading… { $received }
general-updates-downloading-progress = Downloading… { $received } / { $total }
general-updates-verifying = Verifying SHA-256…
general-updates-verified = SHA-256 verified and saved to { $path }
general-updates-reveal-file = Reveal file
general-updates-download-cancelled = Download cancelled.
general-updates-download-failed = Download failed: { $message }

## Settings: Appearance

appearance-label = Appearance and themes
appearance-subtitle = Themes, text size, and contrast.
appearance-theme-tile = Theme { $name }
appearance-builtin = BUILT-IN THEMES ({ $count })
appearance-imported = IMPORTED ZED THEMES
appearance-import = Import Zed theme JSON
appearance-import-desc = Paste any standard Zed theme JSON document to preview and apply it live.
appearance-import-input = Zed theme JSON
appearance-import-apply = Apply Zed theme
appearance-applied = Theme applied
appearance-applied-body = Active theme: { $name }
appearance-invalid = Invalid Zed theme
appearance-typography-label = Typography and reading
appearance-typography = Typography & reading
appearance-typography-desc = Fine-tune prose size, code block size, line height, and interface zoom live.
appearance-prose = Prose size (12–20 px)
appearance-prose-dec = Decrease prose size
appearance-prose-inc = Increase prose size
appearance-prose-value = Prose size { $size }px
appearance-code = Code size (11–18 px)
appearance-code-dec = Decrease code size
appearance-code-inc = Increase code size
appearance-code-value = Code size { $size }px
appearance-line-height = Line height ({ $min }–{ $max })
appearance-line-height-dec = Decrease line height
appearance-line-height-inc = Increase line height
appearance-line-height-value = Line height { $value }
appearance-zoom = UI zoom ({ $increase } / { $decrease } / { $reset })
appearance-zoom-out = Zoom out
appearance-zoom-in = Zoom in
appearance-zoom-value = UI zoom { $percent }
appearance-zoom-reset = Reset zoom
appearance-preview-label = Live typography preview
appearance-preview = LIVE PREVIEW
appearance-preview-text = Native desktop typography scales smoothly across prose, headings, and inline code.
appearance-a11y-label = Accessibility settings
appearance-a11y = Accessibility
appearance-a11y-desc = Motion comfort and high-visibility keyboard focus indicators.
appearance-motion = Reduce motion
appearance-motion-desc = Disable streaming text fade, sparkline animation, and panel spring travel.
appearance-focus = Always show focus rings
appearance-focus-desc = Render crisp 2px high-contrast focus outlines across keyboard-navigated controls.

## Quick Ask history

quick-ask-recent = Recent
quick-ask-recent-label = Recent Quick Asks
quick-ask-undo = Undo
quick-ask-dismissed = Dismissed: { $prompt }
quick-ask-clear-history = Clear
quick-ask-remove-entry = Remove from recent
quick-ask-promote-entry = Open in full chat
quick-ask-status-stopped = Stopped
quick-ask-status-error = Error
quick-ask-status-ended-early = Ended early

## Schema upgrade guard

schema-updated-restart-banner = Shale was updated, restart to continue.

## Error recovery

err-auth-missing = No API key is set for { $provider }. Add one in Settings → Providers.
err-auth-invalid = Invalid API key for { $provider }. Update it in Settings → Providers.
err-rate-limited = Rate limit or quota reached for { $provider }. Try again shortly.
err-rate-limited-wait = Rate limit or quota reached for { $provider }. Try again in { $seconds }s.
err-context-too-long = This chat is too long for { $model }. Compact the branch or switch models.
err-model-not-found = { $model } isn't available from { $provider }. Switch models or check provider settings.
err-model-fallback = this model
err-unreachable-local = Can't reach { $provider } at { $url }. Make sure it is running.
err-unreachable-local-ollama = Can't reach { $provider } at { $url }. Start it with `ollama serve` and try again.
err-unreachable-remote = Can't reach { $provider } at { $url }. Check your connection and try again.
err-unreachable-generic = Can't reach { $provider }. Check your connection and try again.
err-content-filter = { $provider } blocked this request under its content filter.
err-overloaded = { $provider } is temporarily overloaded. Try again shortly.
err-overloaded-wait = { $provider } is temporarily overloaded. Try again in { $seconds }s.
err-provider-rejected = { $provider } ended the reply with an error. Try again or check details.
err-interrupted = Connection dropped before { $provider } finished replying. Try again.
err-other = Something went wrong with { $provider }.
err-details-show = Details
err-details-hide = Hide details
err-action-open-settings = Open provider settings
err-action-add-api-key = Add API key
err-action-retry = Retry
err-action-compact-branch = Compact branch
err-action-switch-model = Switch model
err-action-rescan-local = Rescan local servers

## Global search

search-archived-exclude = Archived
search-archived-include = + Archived
search-archived-only = Archived only
search-archived-exclude-aria = Archived chats hidden; activate to include archived chats
search-archived-include-aria = Archived chats included; activate to show archived chats only
search-archived-only-aria = Archived chats only; activate to hide archived chats
search-badge-archived = Archived
search-filter-tag-aria = Filter tag { $tag }
search-filter-folder-aria = Filter folder { $folder }

## Settings: Data maintenance

data-maintenance-title = Database maintenance
data-maintenance-desc = Compact older databases to reclaim freed disk space, or check attachment storage and remove unreferenced blobs without losing data.
data-maintenance-status-legacy-large = Legacy database ({ $size }) exceeds the 256 MiB automatic compaction limit. Manual compaction needs about { $required } of free disk space and can be cancelled.
data-maintenance-status-legacy = Legacy database ({ $size }) can be compacted to enable automatic space reclamation (needs about { $required } of free disk space).
data-maintenance-status-ok = Database size: { $size }. Automatic space reclamation is active.
data-maintenance-compact-btn = Compact database
data-maintenance-compacting = Compacting database…
data-maintenance-cancel-btn = Cancel
data-maintenance-gc-btn = Clean attachment blobs
data-maintenance-gc-running = Checking attachment blobs…
data-maintenance-compact-done = Compacted from { $before } to { $after }.
data-maintenance-compact-not-needed = Already using automatic space reclamation ({ $pages } free pages reclaimed).
data-maintenance-compact-no-space = Not enough free disk space: needs { $required }, available { $available }.
data-maintenance-compact-no-space-unknown = Not enough free disk space: needs { $required } (available space could not be checked).
data-maintenance-compact-cancelled = Compaction cancelled. The database was left unchanged.
data-maintenance-compact-failed = Compaction failed: { $reason }
data-maintenance-gc-clean = Attachment storage is consistent ({ $blobs } blobs).
data-maintenance-gc-summary = Removed { $deleted } unused blobs ({ $reclaimed }), rebuilt { $rebuilt } links, removed { $stale } stale links, { $dangling } dangling references.
data-maintenance-gc-summary-unreadable = Removed { $deleted } unused blobs ({ $reclaimed }), rebuilt { $rebuilt } links, removed { $stale } stale links, { $dangling } dangling references, { $unreadable } unreadable message rows preserved.

## Screen-reader announcements

a11y-arena-blind-on = Blind mode on
a11y-arena-blind-off = Blind mode off
a11y-arena-blind-revealed = Model identities revealed
a11y-sidebar-selection-count =
    { $count ->
        [one] { $count } chat selected
       *[other] { $count } chats selected
    }
a11y-sidebar-selection-cleared = Selection cleared
a11y-sidebar-archived =
    { $count ->
        [one] Archived { $count } chat
       *[other] Archived { $count } chats
    }
a11y-sidebar-unarchived =
    { $count ->
        [one] Unarchived { $count } chat
       *[other] Unarchived { $count } chats
    }
a11y-sidebar-pinned =
    { $count ->
        [one] Pinned { $count } chat
       *[other] Pinned { $count } chats
    }
a11y-sidebar-unpinned =
    { $count ->
        [one] Unpinned { $count } chat
       *[other] Unpinned { $count } chats
    }
a11y-sidebar-moved-to-folder =
    { $count ->
        [one] Moved { $count } chat to { $folder }
       *[other] Moved { $count } chats to { $folder }
    }
a11y-sidebar-unfiled =
    { $count ->
        [one] Removed { $count } chat from folder
       *[other] Removed { $count } chats from folder
    }
a11y-sidebar-tag-added = Added tag { $tag }
a11y-sidebar-tag-removed = Removed tag { $tag }
a11y-inspector-tab-overview = Inspector: Overview
a11y-inspector-tab-message = Inspector: Message
a11y-inspector-tab-request = Inspector: Request
a11y-inspector-request-loading = Loading request snapshot…
a11y-inspector-request-loaded = Request snapshot loaded
a11y-inspector-request-unavailable = No request snapshot recorded
a11y-keybinding-recording-global = Recording global shortcut. Press keys, or Escape to cancel.
a11y-keybinding-recording-action = Recording shortcut for { $action }. Press keys, or Escape to cancel.
a11y-keybinding-recording-canceled = Shortcut recording canceled
a11y-keybinding-global-saved = Global shortcut saved: { $shortcut }
a11y-keybinding-action-saved = Saved shortcut for { $action }: { $shortcut }
a11y-keybinding-action-reset = Reset shortcut for { $action }
a11y-keybinding-all-reset = Reset all shortcuts to defaults
a11y-keybinding-global-conflict = Global shortcut conflict: { $message }
a11y-keybinding-in-app-conflict = In-app shortcut conflict: { $message }
